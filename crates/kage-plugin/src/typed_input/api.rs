//! Versioned Stav interfaces. All profiles use the Stav config
//! language. A successful editor check is not an approval or a registration.

use std::collections::BTreeSet;
use std::path::Path;

use stav::{Host, ImportRoot, MemoryLoader, RootSpec, Source};

use super::{InputError, Role};

pub(super) const DESCRIPTOR: &str = r#"# The package name and version belong to stav.pkg.stav.
## Capabilities are requests, never grants.
## A hook on a point whose payload carries conversation text must
## also request `context`.
## `session_write` covers the session writes and `read_entries`: it
## does not widen any hook point.
## `tools` adds tools for the model, which may call kage's own tools
## under the user's permission rules.
type Capability = draft_insert | session_status | hook_events | context | session_write | tools | exec
# One typed argument of a declared command. The kind names the same
# kinds the host accepts: text, choice, path, session and flag. A
# choice declares its accepted values.
struct Arg {
    name: Str
    kind: Str
    values: List<Str> = []
    optional: Bool = false
}
struct CommandMeta {
    description: Str = ""
    aliases: List<Str> = []
    args: List<Arg> = []
}
# One key binding. Exactly one of command, action, nop and remove is
# set. The notation is the host key notation, and <leader> expands at
# composition. A remove names an existing binding to drop.
struct KeyBinding {
    lhs: Str
    mode: Str = "global"
    client: Str = "both"
    command: Str = ""
    action: Str = ""
    count: Int = 0
    nop: Bool = false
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
# One parameter of a declared tool. The kind is string, integer,
# number, boolean, or list for a list of strings. A string with values
# takes only those.
struct Param {
    name: Str
    kind: Str = "string"
    description: Str = ""
    values: List<Str> = []
    optional: Bool = false
}
# One tool the model can call. `schema` replaces `params` with a JSON
# schema written as text. The risk is read, write, exec or network, and
# decides what the permission rules ask. A parallel tool may run beside
# others. A tool with the name of a kage tool must set `replaces`.
struct ToolMeta {
    description: Str
    params: List<Param> = []
    schema: Str = ""
    risk: Str = "exec"
    parallel: Bool = false
    replaces: Bool = false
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
    hooks: Map<Str, HookMeta> = {}
    hook_groups: Map<Str, HookGroupMeta> = {}
    events: Map<Str, EventMeta> = {}
    resources: Option<ResourceDirs>
    settings: Map<Str, SettingField> = {}
    projections: Map<Str, ProjectionMeta> = {}
    tools: Map<Str, ToolMeta> = {}
}
"#;

pub(super) const EXTENSION: &str = r#"# Handler addresses name module functions directly.
# Their input is unrefined Str or Int, possibly through a plain alias;
# a hook handler may instead take the tagged `HookInput`.
## A command may insert text into the prompt draft, show text to the
## client that ran it, and use every effect below.
type CommandEffect = insert(text: Str) | show(text: Str) | ask(dialog: Dialog, state: Str = "", next: FnName<Fn(Str, Option<Str>) -> List<CommandEffect>>) | badge(text: Str) | note(text: Str) | emit(event: Str, pattern: Str = "", payload: Str = "{}") | schedule(key: Str, payload: Str = "") | defer(key: Str, payload: Str = "", delay_ms: Int) | repeat(key: Str, payload: Str = "", every_ms: Int) | cancel(key: Str) | fork(at: Str = "") | fork_to(at: Str = "") | switch(target: Str) | label(anchor: Str, text: Str = "") | append(kind: Str, data: Str = "{}") | send(text: Str, trigger_turn: Bool = true) | compact | read_sessions(key: Str) | read_entries(key: Str) | read_usage(key: Str) | set_option(name: Str, value: Str) | highlight(group: Str, fg: Str = "", bg: Str = "", bold: Bool = false, italic: Bool = false, underline: Bool = false, dim: Bool = false, reverse: Bool = false, link: Str = "") | read_options(key: Str) | read_themes(key: Str) | read_highlight(key: Str, group: Str) | restart_mcp(server: Str) | set_slot(slot: Str, rows: List<SlotRow>) | clear_slot(slot: Str)
## `ask` opens a dialog on the client that ran the command and hands
## `state` and the answer to `next`, whose effects follow. The answer is
## the `value` of the picked choice, `yes` for a confirmed question, or
## the entered text. It is none when the user dismissed the dialog,
## declined the question or uses a client without dialogs.
type Dialog = pick(title: Str, choices: List<Choice>) | confirm(title: Str, message: Str) | prompt(title: Str, placeholder: Str = "") | edit(title: Str, text: Str = "")
## One row of a `pick` dialog. An empty `value` stands for the label.
struct Choice {
    label: Str
    value: Str = ""
    detail: Str = ""
}
## `on_finish` receives how many runs ended so far.
type StatusEffect = badge(text: Str)
## `note` notifies the user. `badge` shows text in the status bar, and
## an empty text removes it. `insert` and `badge` need the capabilities
## `draft_insert` and `session_status`.
## `emit(event, pattern, payload)` fires a known notification or an
## event a package declares. `payload` is JSON text. Events nest at
## most 16 deep, and one whose payload carries conversation text needs
## `context`.
## `schedule`, `defer` and `repeat` run the package's own timer `key`
## now, after `delay_ms`, or every `every_ms`, which is at least 50. A
## pending run of the same timer is replaced, and `cancel` drops it. A
## timer whose handler fails does not run again.
type ObserveEffect = note(text: Str) | badge(text: Str) | emit(event: Str, pattern: Str = "", payload: Str = "{}") | schedule(key: Str, payload: Str = "") | defer(key: Str, payload: Str = "", delay_ms: Int) | repeat(key: Str, payload: Str = "", every_ms: Int) | cancel(key: Str) | fork(at: Str = "") | fork_to(at: Str = "") | switch(target: Str) | label(anchor: Str, text: Str = "") | append(kind: Str, data: Str = "{}") | send(text: Str, trigger_turn: Bool = true) | compact | read_sessions(key: Str) | read_entries(key: Str) | read_usage(key: Str) | set_option(name: Str, value: Str) | highlight(group: Str, fg: Str = "", bg: Str = "", bold: Bool = false, italic: Bool = false, underline: Bool = false, dim: Bool = false, reverse: Bool = false, link: Str = "") | read_options(key: Str) | read_themes(key: Str) | read_highlight(key: Str, group: Str) | restart_mcp(server: Str) | set_slot(slot: Str, rows: List<SlotRow>) | clear_slot(slot: Str)
## A timer handler receives the payload it was armed with.
type TimerEffect = note(text: Str) | badge(text: Str) | emit(event: Str, pattern: Str = "", payload: Str = "{}") | schedule(key: Str, payload: Str = "") | defer(key: Str, payload: Str = "", delay_ms: Int) | repeat(key: Str, payload: Str = "", every_ms: Int) | cancel(key: Str) | fork(at: Str = "") | fork_to(at: Str = "") | switch(target: Str) | label(anchor: Str, text: Str = "") | append(kind: Str, data: Str = "{}") | send(text: Str, trigger_turn: Bool = true) | compact | read_sessions(key: Str) | read_entries(key: Str) | read_usage(key: Str) | set_option(name: Str, value: Str) | highlight(group: Str, fg: Str = "", bg: Str = "", bold: Bool = false, italic: Bool = false, underline: Bool = false, dim: Bool = false, reverse: Bool = false, link: Str = "") | read_options(key: Str) | read_themes(key: Str) | read_highlight(key: Str, group: Str) | restart_mcp(server: Str) | set_slot(slot: Str, rows: List<SlotRow>) | clear_slot(slot: Str)
## The session effects act on the session the handler was called for.
## `fork(at)` forks it at the entry whose id starts with `at`, or at the
## latest entry when `at` is empty. `fork_to(at)` also moves the session
## onto the fork. `switch(target)` moves it onto the record at the path
## `target`. All three pass the `session_before_fork` and
## `session_before_switch` guards.
## `label(anchor, text)` labels an entry, and an empty text clears the
## label. `append(kind, data)` adds a custom entry with JSON text.
## `send(text)` gives a running turn a user message. An idle session
## starts a turn for it, unless `trigger_turn` is false. `compact` asks
## for a compaction.
## A read runs the timer `key` with its result as JSON text:
## `read_sessions` the open sessions, `read_entries` the entries of the
## session, `read_usage` its token usage.
## `switch`, `fork_to`, `append`, `send` and `read_entries` need the
## `session_write` capability.
## `set_option(name, value)` sets an option of the running kage, with
## the value written as text. The option `theme` switches the theme. A
## change fires `option_set`, which counts toward the limit of `emit`.
## `highlight(group, ..)` styles a highlight group. A `link` to another
## group wins over the other fields. A theme switch drops the styles of
## the `Kage*` groups.
## `read_options`, `read_themes` and `read_highlight` run the timer
## `key` with the option values by name, the theme names, or the style
## of a group with its links followed.
## `restart_mcp(server)` restarts an MCP server of the session before
## its next run, and needs the `exec` capability.
## `set_slot(slot, rows)` lays out a region of the terminal UI, and
## `clear_slot(slot)` restores it. The slots are `header`, `activity`,
## `input_pill`, `footer` and `start`. `footer` takes up to four rows,
## and `start` shows every `left` item of its rows on a line of its own.
## The other slots take one row. The last package that sets a slot wins.
## Both need the `session_status` capability.
## A `segment` is one of kage's own components, such as `model`, and a
## `span` is text of the package. Its colors are highlight groups, theme
## roles or color names.
type SlotItem = segment(name: Str) | span(text: Str, hl: Str = "", fg: Str = "", bg: Str = "", bold: Bool = false, dim: Bool = false, italic: Bool = false, underline: Bool = false)
struct SlotRow {
    left: List<SlotItem> = []
    right: List<SlotItem> = []
    sep: Str = " "
}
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
## A tool handler takes the input as JSON text and answers with its
## result, or with calls of other tools. `call` runs them in order under
## the user's permission rules, and hands `state` and one answer per call
## to `next`, which answers the same way. A tool that a tool calls cannot
## call others. `detail` is JSON text for the client that draws the
## result, and `status` shows while the calls run.
struct Call {
    tool: Str
    input: Str = "{}"
}
type Answer = ok(text: Str, detail: Str) | failed(error: Str)
type ToolReply = done(text: Str, detail: Str = "{}") | fail(error: Str) | call(calls: List<Call>, state: Str = "", next: FnName<Fn(Str, List<Answer>) -> ToolReply>, status: Str = "")
struct Tool {
    run: FnName<Fn(Str) -> ToolReply>
}
struct Transform {
    run: FnName<Fn(Str) -> Str>
}
struct Guard {
    run: FnName<Fn(Str) -> Option<GuardEffect>>
}
struct Root {
    commands: Map<Str, Command> = {} block command
    hooks: Map<Str, Hook> = {} block hook
    transforms: Map<Str, Transform> = {} block transform
    guards: Map<Str, Guard> = {} block guard
    projections: Map<Str, Projection> = {} block projection
    timers: Map<Str, Timer> = {} block timer
    tools: Map<Str, Tool> = {} block tool
    on_finish: Option<FnName<Fn(Int) -> List<StatusEffect>>>
}
"#;

/// Host-selected schema identity, independent of the Stav interface format.
/// The descriptor names the API for
/// the fixed extension entry, not a runtime or a source path.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Profile {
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
    if matches!(role, Role::Composition { .. }) {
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
    /// Commands may insert text into the prompt draft.
    DraftInsert,
    /// Handlers may show a badge in the status bar and lay out the slots
    /// around the conversation.
    SessionStatus,
    /// Declared hook handlers may be asked at the host hook points.
    HookEvents,
    /// Consent for the hook points whose payloads carry conversation
    /// text. Declared alongside `hook_events`; a hook on such a point
    /// is refused without it.
    Context,
    /// Session writes and reads: `switch`, `fork_to`, `append`, `send`
    /// and `read_entries`.
    SessionWrite,
    /// Tools for the model, which may call kage's own tools under the
    /// user's permission rules.
    Tools,
    /// Restarting the MCP servers the user configured.
    Exec,
}

impl Capability {
    /// Every capability, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::DraftInsert,
        Self::SessionStatus,
        Self::HookEvents,
        Self::Context,
        Self::SessionWrite,
        Self::Tools,
        Self::Exec,
    ];

    /// The name a descriptor and a grant spell.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::DraftInsert => "draft_insert",
            Self::SessionStatus => "session_status",
            Self::HookEvents => "hook_events",
            Self::Context => "context",
            Self::SessionWrite => "session_write",
            Self::Tools => "tools",
            Self::Exec => "exec",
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
            Self::SessionStatus => "show text in the status bar",
            Self::HookEvents => "run handlers when things happen in a session",
            Self::Context => "read and change conversation and prompt text",
            Self::SessionWrite => "read, switch, fork and write sessions",
            Self::Tools => "give the model tools, which may call kage's own",
            Self::Exec => "restart MCP servers",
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
        super::snapshot::extension::read_metadata(root, expected_owner)
    }
}

#[cfg(test)]
mod tests;
