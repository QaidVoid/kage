//! Versioned Stav interfaces. All profiles use the Stav config
//! language. A successful editor check is not an approval or a registration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kage_core::config::{AcpAgent, CustomProviderConfig, McpServer};
use stav::{Host, ImportRoot, MemoryLoader, RootSpec, Source};

use super::{InputError, Role};
use crate::events::DiscoveryEntries;

pub(super) const DESCRIPTOR: &str = r#"# The package name and version belong to stav.pkg.stav.
## Capabilities are requests, never grants.
## A hook on a point whose payload carries conversation text must
## also request `context`.
## `session_write` covers the session writes and `read_entries`: it
## does not widen any hook point.
## `tools` adds tools for the model, which may call kage's own tools
## under the user's permission rules.
type Capability = draft_insert | session_status | hook_events | context | session_write | tools | mcp | fs_write
# One typed argument of a declared command. The kind names the same
# kinds the host accepts: text, choice, path, session and flag. A
# choice declares its accepted values.
struct Arg {
    name: Str
    kind: Str
    values: List<Str> = []
    optional: Bool = false
}
# One command. With the name of a kage command it runs only as
# `<package>.<name>`, unless it sets `replaces`.
struct CommandMeta {
    description: Str = ""
    aliases: List<Str> = []
    args: List<Arg> = []
    replaces: Bool = false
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
# Declared resource directories per class. All but themes hold text for
# the model, so declaring one also needs the `context` capability.
struct ResourceDirs {
    skills: List<Str> = []
    templates: List<Str> = []
    agents: List<Str> = []
    themes: List<Str> = []
}
# One MCP server, with either a command to run or a url. The command has
# to be listed in `programs`, or the server of the url in `hosts`.
struct ServerMeta {
    command: Option<Str>
    args: List<Str> = []
    env: Map<Str, Str> = {}
    url: Option<Str>
    headers: Map<Str, Str> = {}
    disabled_tools: List<Str> = []
    startup_timeout_secs: Option<Int>
}
# One external ACP agent. The command has to be listed in `programs`.
struct AcpAgentMeta {
    command: Str
    args: List<Str> = []
    env: Map<Str, Str> = {}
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
# One model of a declared provider, as `providers.custom` in the user's
# settings describes it.
struct ModelCost { input: Float, output: Float, cache_read: Option<Float>, cache_write: Option<Float> }
struct ModelMeta {
    id: Str
    name: Option<Str>
    context: Option<Int>
    max_output: Option<Int>
    reasoning: Option<Bool>
    efforts: Option<List<Str>>
    input: Option<List<Str>>
    produces: Option<List<Str>>
    interleaved: Option<Str>
    cost: Option<ModelCost>
}
# One model provider. The kind is openai, anthropic or gemini, the wire
# format its server speaks. `hosts` has to list the servers of its URLs,
# and `env` the variable of its key, which is `<ID>_API_KEY`, or none
# when api_key_env is empty. That grant also covers the saved key.
struct ProviderMeta {
    kind: Str = "openai"
    base_url: Str
    display_name: Option<Str>
    api_key_env: Option<Str>
    models_url: Option<Str>
    headers: Map<Str, Str> = {}
    models: List<ModelMeta> = []
    tool_use: Bool = true
    thinking: Bool = false
    caching: Bool = false
    input_includes_cache: Bool = false
}
## `hosts` lists the servers `http` may reach, where `*` is any server,
## `env` the variables `read_env` may read, and `programs` what `run` may
## start. The user grants each entry on its own.
struct Root {
    descriptor_version: Int
    api: Int
    capabilities: List<Capability>
    hosts: List<Str> = []
    env: List<Str> = []
    programs: List<Str> = []
    description: Str = ""
    authors: List<Str> = []
    license: Option<Str>
    homepage: Option<Str>
    repository: Option<Str>
    tags: List<Str> = []
    providers: Map<Str, ProviderMeta> = {}
    mcp_servers: Map<Str, ServerMeta> = {}
    acp_agents: Map<Str, AcpAgentMeta> = {}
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
type CommandEffect = insert(text: Str) | show(text: Str) | ask(dialog: Dialog, state: Str = "", next: FnName<Fn(Str, Option<Str>) -> List<CommandEffect>>) | note(text: Str) | badge(text: Str) | emit(event: Str, pattern: Str = "", payload: Str = "{}") | schedule(key: Str, payload: Str = "") | defer(key: Str, payload: Str = "", delay_ms: Int) | repeat(key: Str, payload: Str = "", every_ms: Int) | cancel(key: Str) | fork(at: Str = "") | fork_to(at: Str = "") | switch(target: Str) | label(anchor: Str, text: Str = "") | append(kind: Str, data: Str = "{}") | send(text: Str, trigger_turn: Bool = true) | compact | set_option(name: Str, value: Str) | highlight(group: Str, fg: Str = "", bg: Str = "", bold: Bool = false, italic: Bool = false, underline: Bool = false, dim: Bool = false, reverse: Bool = false, link: Str = "") | restart_mcp(server: Str) | set_slot(slot: Str, rows: List<SlotRow>) | clear_slot(slot: Str) | store(name: Str, value: Str) | forget(name: Str) | session_store(name: Str, value: Str) | session_forget(name: Str) | turn_field(name: Str, text: Str) | write_file(path: Str, text: Str) | read_sessions(state: Str = "", next: FnName<Fn(Str, Str) -> List<CommandEffect>>) | read_entries(state: Str = "", next: FnName<Fn(Str, Str) -> List<CommandEffect>>) | read_usage(state: Str = "", next: FnName<Fn(Str, SessionUsage) -> List<CommandEffect>>) | read_options(state: Str = "", next: FnName<Fn(Str, Str) -> List<CommandEffect>>) | read_themes(state: Str = "", next: FnName<Fn(Str, Str) -> List<CommandEffect>>) | read_highlight(group: Str, state: Str = "", next: FnName<Fn(Str, Str) -> List<CommandEffect>>) | read_env(name: Str, state: Str = "", next: FnName<Fn(Str, Option<Str>) -> List<CommandEffect>>) | read_store(state: Str = "", next: FnName<Fn(Str, Map<Str, Str>) -> List<CommandEffect>>) | read_session_store(state: Str = "", next: FnName<Fn(Str, Map<Str, Str>) -> List<CommandEffect>>) | read_clock(state: Str = "", next: FnName<Fn(Str, Clock) -> List<CommandEffect>>) | read_file(path: Str, state: Str = "", next: FnName<Fn(Str, FileReply) -> List<CommandEffect>>) | http(url: Str, method: Str = "GET", headers: Map<Str, Str> = {}, body: Str = "", timeout_secs: Int = 30, state: Str = "", next: FnName<Fn(Str, HttpReply) -> List<CommandEffect>>) | run(program: Str, args: List<Str> = [], stdin: Str = "", timeout_secs: Int = 30, state: Str = "", next: FnName<Fn(Str, RunReply) -> List<CommandEffect>>)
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
type Effect = note(text: Str) | badge(text: Str) | emit(event: Str, pattern: Str = "", payload: Str = "{}") | schedule(key: Str, payload: Str = "") | defer(key: Str, payload: Str = "", delay_ms: Int) | repeat(key: Str, payload: Str = "", every_ms: Int) | cancel(key: Str) | fork(at: Str = "") | fork_to(at: Str = "") | switch(target: Str) | label(anchor: Str, text: Str = "") | append(kind: Str, data: Str = "{}") | send(text: Str, trigger_turn: Bool = true) | compact | set_option(name: Str, value: Str) | highlight(group: Str, fg: Str = "", bg: Str = "", bold: Bool = false, italic: Bool = false, underline: Bool = false, dim: Bool = false, reverse: Bool = false, link: Str = "") | restart_mcp(server: Str) | set_slot(slot: Str, rows: List<SlotRow>) | clear_slot(slot: Str) | store(name: Str, value: Str) | forget(name: Str) | session_store(name: Str, value: Str) | session_forget(name: Str) | turn_field(name: Str, text: Str) | write_file(path: Str, text: Str) | read_sessions(state: Str = "", next: FnName<Fn(Str, Str) -> List<Effect>>) | read_entries(state: Str = "", next: FnName<Fn(Str, Str) -> List<Effect>>) | read_usage(state: Str = "", next: FnName<Fn(Str, SessionUsage) -> List<Effect>>) | read_options(state: Str = "", next: FnName<Fn(Str, Str) -> List<Effect>>) | read_themes(state: Str = "", next: FnName<Fn(Str, Str) -> List<Effect>>) | read_highlight(group: Str, state: Str = "", next: FnName<Fn(Str, Str) -> List<Effect>>) | read_env(name: Str, state: Str = "", next: FnName<Fn(Str, Option<Str>) -> List<Effect>>) | read_store(state: Str = "", next: FnName<Fn(Str, Map<Str, Str>) -> List<Effect>>) | read_session_store(state: Str = "", next: FnName<Fn(Str, Map<Str, Str>) -> List<Effect>>) | read_clock(state: Str = "", next: FnName<Fn(Str, Clock) -> List<Effect>>) | read_file(path: Str, state: Str = "", next: FnName<Fn(Str, FileReply) -> List<Effect>>) | http(url: Str, method: Str = "GET", headers: Map<Str, Str> = {}, body: Str = "", timeout_secs: Int = 30, state: Str = "", next: FnName<Fn(Str, HttpReply) -> List<Effect>>) | run(program: Str, args: List<Str> = [], stdin: Str = "", timeout_secs: Int = 30, state: Str = "", next: FnName<Fn(Str, RunReply) -> List<Effect>>)
## A timer handler receives the payload it was armed with.
## An effect with `next` asks for something and hands `state` and the
## answer to the function `next`, whose effects follow. In a command the
## effects after it wait for the answer. Elsewhere `read_file`, `http`
## and `run` let them go on, and `next` runs when the answer is there.
## `read_sessions`, `read_entries`, `read_options`, `read_themes` and
## `read_highlight` answer with JSON text.
## `read_env(name)` answers with a variable of the session's environment
## and needs the grant `env:<name>`.
## `store(name, value)` keeps a text between runs of kage, `forget(name)`
## drops it and `read_store` answers with all of them. A package sees
## only its own.
## `session_store(name, value)`, `session_forget(name)` and
## `read_session_store` do the same with the values of one session. They
## are saved with it: a fork takes them along, and a rewind brings back
## the ones of that point. A package keeps at most 64 KiB in a session.
## `read_file(path)` reads a text file of the project, and
## `write_file(path, text)` writes one, which needs `fs_write`. Files
## that hold secrets, such as `.env`, are out of reach.
type FileReply = file(text: Str) | failed(error: Str)
## `http` sends a request and needs the grant `net:<host>`. `headers` of
## the response are by lowercase name. A redirect is not followed. A body
## is cut at 2 MB, and `truncated` tells.
type HttpReply = response(status: Int, body: Str, headers: Map<Str, Str>, truncated: Bool) | failed(error: Str)
## `run` starts a program in the project directory, without a shell, and
## needs the grant `run:<program>`. Each output is cut at 1 MiB. A signal
## gives the code -1.
type RunReply = exited(code: Int, stdout: Str, stderr: Str, truncated: Bool) | failed(error: Str)
## `unix_ms` counts milliseconds since 1970 in UTC. `local` is the local
## time as `2026-12-31T23:59:59+01:00`.
struct Clock {
    unix_ms: Int
    local: Str
}
## Tokens of one reply or of several. The four do not overlap.
struct TokenCount {
    input: Int
    output: Int
    cache_read: Int
    cache_write: Int
}
## One finished reply of the model. `cost` is in USD, and none when kage
## knows no price. Both times count from sending the request, and
## `first_token_ms` is none for a reply without text, thinking or calls.
struct ModelReply {
    id: Str
    usage: TokenCount
    model: Str
    effort: Option<Str>
    cost: Option<Float>
    first_token_ms: Option<Int>
    took_ms: Int
}
## How good a cost is. It is `incomplete` when some replies had no price.
type CostStatus = recorded | estimated | incomplete
## The answer to `read_usage`, also while a run goes on. The window is 0
## when kage does not know it. `cache_expires_at` is when the provider
## drops the cached prompt, in Unix milliseconds.
struct SessionUsage {
    total: TokenCount
    context_used: Int
    context_window: Int
    context_estimated: Bool
    cost: Float
    cost_status: CostStatus
    model: Str
    effort: Option<Str>
    limits: List<UsageLimit>
    cache_expires_at: Option<Int>
}
## A usage limit the provider sent with the latest reply, as the percent
## used and the time it is whole again, in Unix milliseconds.
struct UsageLimit {
    name: Str
    used_percent: Float
    resets_at: Option<Int>
}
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
## `switch`, `fork_to`, `append`, `send` and `read_entries` need the
## `session_write` capability.
## `set_option(name, value)` sets an option of the running kage, with
## the value written as text. The option `theme` switches the theme. A
## change fires `option_set`, which counts toward the limit of `emit`.
## `highlight(group, ..)` styles a highlight group. A `link` to another
## group wins over the other fields. A theme switch drops the styles of
## the `Kage*` groups.
## `restart_mcp(server)` restarts an MCP server of the session before
## its next run, and needs the `mcp` capability.
## `set_slot(slot, rows)` lays out a region of the terminal UI, and
## `clear_slot(slot)` restores it. The slots are `header`, `activity`,
## `input_pill`, `input_status`, `footer` and `start`. `footer` takes up
## to four rows, and `start` shows every `left` item of its rows on a
## line of its own.
## The other slots take one row. The last package that sets a slot wins.
## Both need the `session_status` capability.
## `turn_field(name, text)` shows `text`, at most 120 characters, on the
## line that closes the turn and saves it with the session. Setting the
## same name again replaces it, and an empty text removes it. A hook sets
## it on the turn it was called for, and a command on the latest one. It
## needs the `session_status` capability.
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
## `host` tag, or the spelled fields of `turn_end`, `agent_end` and
## `message_end` when the payload has them; an emit's delivery carries the
## emitter's payload under the `emitted` tag, so a handler never
## reads a host field an emission did not supply. `matched` is the
## match value and `payload` the whole payload JSON; an emitted
## delivery names the emitter and carries the payload text in `data`.
## A custom event delivers the plain payload text, like `run`.
type HookInput = host(event: Str, matched: Str, payload: Str) | turn_end(index: Int, had_tool_calls: Bool) | agent_end(ok: Bool) | message_end(reply: ModelReply) | emitted(origin: Str, emitter: Str, event: Str, matched: Str, data: Str)
struct Hook {
    run: Option<FnName<Fn(Str) -> List<Effect>>>
    run_event: Option<FnName<Fn(HookInput) -> List<Effect>>>
}
struct Timer {
    run: FnName<Fn(Str) -> List<Effect>>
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
## A completion source gets the text before the cursor and offers what
## could stand there instead. `value` takes the place of `replaces`,
## which is how the text before the cursor ends, or of its last word.
## The popup shows `label`, or else the value, and `detail` beside it.
type CompleteEffect = offer(value: Str, label: Str = "", detail: Str = "", replaces: Option<Str> = none) | read_sessions(state: Str = "", next: FnName<Fn(Str, Str) -> List<CompleteEffect>>) | read_entries(state: Str = "", next: FnName<Fn(Str, Str) -> List<CompleteEffect>>) | read_usage(state: Str = "", next: FnName<Fn(Str, SessionUsage) -> List<CompleteEffect>>) | read_options(state: Str = "", next: FnName<Fn(Str, Str) -> List<CompleteEffect>>) | read_themes(state: Str = "", next: FnName<Fn(Str, Str) -> List<CompleteEffect>>) | read_highlight(group: Str, state: Str = "", next: FnName<Fn(Str, Str) -> List<CompleteEffect>>) | read_env(name: Str, state: Str = "", next: FnName<Fn(Str, Option<Str>) -> List<CompleteEffect>>) | read_store(state: Str = "", next: FnName<Fn(Str, Map<Str, Str>) -> List<CompleteEffect>>) | read_session_store(state: Str = "", next: FnName<Fn(Str, Map<Str, Str>) -> List<CompleteEffect>>) | read_clock(state: Str = "", next: FnName<Fn(Str, Clock) -> List<CompleteEffect>>) | read_file(path: Str, state: Str = "", next: FnName<Fn(Str, FileReply) -> List<CompleteEffect>>) | http(url: Str, method: Str = "GET", headers: Map<Str, Str> = {}, body: Str = "", timeout_secs: Int = 30, state: Str = "", next: FnName<Fn(Str, HttpReply) -> List<CompleteEffect>>) | run(program: Str, args: List<Str> = [], stdin: Str = "", timeout_secs: Int = 30, state: Str = "", next: FnName<Fn(Str, RunReply) -> List<CompleteEffect>>)
struct Completion {
    run: FnName<Fn(Str) -> List<CompleteEffect>>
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
    completions: Map<Str, Completion> = {} block completion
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

/// What a package may ask for and a user may grant.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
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
    Mcp,
    /// Writing files in the project directory.
    FsWrite,
    /// Requests to one host, or to any with `*`.
    Net(String),
    /// Reading one environment variable.
    Env(String),
    /// Starting one program.
    Run(String),
}

impl Capability {
    /// Every capability that takes no scope, in declaration order.
    pub const PLAIN: [Self; 8] = [
        Self::DraftInsert,
        Self::SessionStatus,
        Self::HookEvents,
        Self::Context,
        Self::SessionWrite,
        Self::Tools,
        Self::Mcp,
        Self::FsWrite,
    ];

    /// The spellings of the capabilities that take a scope.
    pub const SCOPED: [&str; 3] = ["net:<host>", "env:<variable>", "run:<program>"];

    /// The name a grant spells.
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::DraftInsert => "draft_insert".to_owned(),
            Self::SessionStatus => "session_status".to_owned(),
            Self::HookEvents => "hook_events".to_owned(),
            Self::Context => "context".to_owned(),
            Self::SessionWrite => "session_write".to_owned(),
            Self::Tools => "tools".to_owned(),
            Self::Mcp => "mcp".to_owned(),
            Self::FsWrite => "fs_write".to_owned(),
            Self::Net(host) => format!("net:{host}"),
            Self::Env(name) => format!("env:{name}"),
            Self::Run(program) => format!("run:{program}"),
        }
    }

    /// The capability called `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let scope = |scope: &str| scope.to_owned();
        match name.split_once(':') {
            Some(("net", host)) if is_host(host) => Some(Self::Net(scope(host))),
            Some(("env", name)) if is_variable(name) => Some(Self::Env(scope(name))),
            Some(("run", program)) if is_program(program) => Some(Self::Run(scope(program))),
            Some(_) => None,
            None => Self::PLAIN.into_iter().find(|cap| cap.name() == name),
        }
    }

    /// What it lets a package do, in a few words.
    #[must_use]
    pub fn summary(&self) -> String {
        let plain = match self {
            Self::DraftInsert => "insert text into the prompt draft",
            Self::SessionStatus => "show text in the bars around the conversation",
            Self::HookEvents => "run handlers when things happen in a session",
            Self::Context => "read and change conversation and prompt text",
            Self::SessionWrite => "read, switch, fork and write sessions",
            Self::Tools => "give the model tools, which may call kage's own",
            Self::Mcp => "restart MCP servers",
            Self::FsWrite => "write files in the project",
            Self::Net(host) if host == "*" => "send requests to any public server",
            Self::Net(host) => return format!("send requests to {host}"),
            Self::Env(name) => return format!("read the environment variable {name}"),
            Self::Run(program) => return format!("run {program} with any arguments"),
        };
        plain.to_owned()
    }
}

/// Whether `text` is `*`, or a host name or address as URLs spell it.
fn is_host(text: &str) -> bool {
    text == "*" || url::Host::parse(text).is_ok_and(|host| host.to_string() == text)
}

fn is_variable(text: &str) -> bool {
    !text.is_empty() && !text.contains(|c: char| c == '=' || c.is_whitespace() || c.is_control())
}

/// Whether `text` names a program on the `PATH` or by its full path. A
/// path inside the project would let the project choose what runs.
fn is_program(text: &str) -> bool {
    !text.is_empty()
        && !text.contains(char::is_control)
        && (Path::new(text).is_absolute() || !text.contains(['/', '\\']))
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
    /// The model providers it declares, by id.
    pub providers: BTreeMap<String, CustomProviderConfig>,
    /// The MCP servers it declares, by name.
    pub mcp_servers: BTreeMap<String, McpServer>,
    /// The external ACP agents it declares, by name.
    pub acp_agents: BTreeMap<String, AcpAgent>,
    /// The directories it declares, relative to its own.
    pub resources: DiscoveryEntries,
    /// What it says about itself.
    pub about: About,
}

/// What a package says about itself in its `kage.plugin.stav`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct About {
    /// One line on what the package does.
    pub description: Option<String>,
    /// Who wrote the package.
    pub authors: Vec<String>,
    /// An SPDX license expression.
    pub license: Option<String>,
    /// The package's home page.
    pub homepage: Option<String>,
    /// Where the package is developed.
    pub repository: Option<String>,
    /// Keywords to find the package by.
    pub tags: Vec<String>,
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
