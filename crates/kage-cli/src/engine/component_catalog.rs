//! Typed catalog of the components compiled into the host: every
//! built-in tool, slash command, keymap action, slot, status segment,
//! theme, provider, agent, session mode, compaction stage and hook
//! point, and the native services no customization may replace.
//!
//! The catalog is inert data. Reading it registers no tool, runs no
//! command and changes no session. Items that arrive at run time
//! (plugins, MCP servers, prompts, skills, and the themes, providers,
//! agents and key mappings a user defines) are not components.

use std::fmt;
use std::sync::{Arc, LazyLock, mpsc};

use kage_core::SessionId;
use kage_core::agents::{AgentDef, AgentDefs};
use kage_core::config::{
    AcpConfig, AgentsConfig, BuiltinProviderOverride, Config, EditToolConfig, GrepToolConfig,
    ListingToolConfig, MediaToolConfig, ReadToolConfig, ShellConfig, ShellToolConfig,
    SpeechToolConfig, ToolToggle, WebFetchToolConfig, WebSearchConfig,
};
use kage_core::keymap::{ACTIONS, ActionDef};
use kage_core::permissions::{PermissionAction, PermissionsConfig};
use kage_loop::compact::CompactionStage;
use kage_mcp::McpManager;
use kage_plugin::slots::{BUILTIN_COMPONENTS, default_spec};
use kage_plugin::{KNOWN_EVENTS, SharedHostLog, SlotName, SlotSpec};
use kage_tools::{Tool, ToolRegistry, configured_registry};
use kage_tui::Theme;
use kage_tui::command::{BUILTIN_COMMANDS, CommandSpec, find_builtin_command};

use super::media_tool::register_media_tools;
use super::{
    AGENT_TOOL, ASK_USER_QUESTION_TOOL, EDIT_IMAGE_TOOL, EXIT_PLAN_TOOL, GENERATE_IMAGE_TOOL,
    GENERATE_MUSIC_TOOL, GENERATE_SPEECH_TOOL, Input, MAILBOX_TOOL, QuestionTool, SWARM_TOOL,
    Session, per_run_tools,
};
use crate::auth::AuthStore;
use crate::providers::{KnownProvider, known_providers};
use crate::rpc::{MODES, PLAN_MODE, PermissionMode, offered_modes};

pub(crate) mod reference;
#[cfg(test)]
mod tests;

/// Identity of a component. Items of two categories that share a name
/// are different components, and [`fmt::Display`] keeps them apart as
/// `<category>:<name>`, for example `tool:agent` and `segment:model`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComponentId {
    /// The permission gate that judges tool calls.
    Approval,
    /// Session recordings and saved settings.
    Persistence,
    /// Saved credentials.
    CredentialStore,
    /// The native client shell that keeps its own quit, cancel and
    /// approval controls. It runs no commands and is unrelated to
    /// [`ToolId::Shell`].
    RecoveryShell,
    /// A built-in tool.
    Tool(ToolId),
    /// A built-in slash command.
    Command(CommandId),
    /// An action a key mapping can name, held as its entry in
    /// [`ACTIONS`].
    Action(&'static ActionDef),
    /// A region of the terminal UI that components fill.
    Slot(SlotName),
    /// A built-in component a slot can show.
    Segment(SegmentId),
    /// A bundled theme.
    Theme(ThemeId),
    /// A provider kage registers by id.
    Provider(KnownProvider),
    /// A built-in agent definition.
    Agent(&'static AgentDef),
    /// A session mode.
    Mode(ModeId),
    /// A stage of a compaction pass. What triggers a pass is no
    /// component.
    Compaction(CompactionStage),
    /// An event plugins can hook.
    Hook(HookId),
}

impl fmt::Display for ComponentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Approval => f.write_str("host:approval"),
            Self::Persistence => f.write_str("host:persistence"),
            Self::CredentialStore => f.write_str("host:credential_store"),
            Self::RecoveryShell => f.write_str("host:recovery_shell"),
            Self::Tool(id) => write!(f, "tool:{}", id.name()),
            Self::Command(id) => write!(f, "command:{}", id.spec().name),
            Self::Action(def) => write!(f, "action:{}", def.name),
            Self::Slot(slot) => write!(f, "slot:{}", slot.name()),
            Self::Segment(id) => write!(f, "segment:{}", id.0),
            Self::Theme(id) => write!(f, "theme:{}", id.0),
            Self::Provider(provider) => write!(f, "provider:{}", provider.id),
            Self::Agent(def) => write!(f, "agent:{}", def.name),
            Self::Mode(id) => write!(f, "mode:{}", id.name()),
            Self::Compaction(stage) => write!(f, "compaction:{}", stage.name()),
            Self::Hook(id) => write!(f, "hook:{}", id.0.0),
        }
    }
}

/// The components that must be present and protected.
const PROTECTED: [ComponentId; 4] = [
    ComponentId::Approval,
    ComponentId::Persistence,
    ComponentId::CredentialStore,
    ComponentId::RecoveryShell,
];

/// A tool compiled into kage, whether every session registers it or only
/// some do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolId {
    /// `read`.
    Read,
    /// `write`.
    Write,
    /// `edit`.
    Edit,
    /// `shell`, which runs commands for the model.
    Shell,
    /// `grep`.
    Grep,
    /// `find`.
    Find,
    /// `ls`.
    Ls,
    /// `web_fetch`.
    WebFetch,
    /// `web_search`.
    WebSearch,
    /// `todo_list`.
    TodoList,
    /// `agent`, registered while agents may nest deeper.
    Agent,
    /// `swarm`, registered while agents may nest deeper.
    Swarm,
    /// `send_message`, registered in sessions with agents.
    SendMessage,
    /// `ask_user_question`, registered when a client can answer.
    AskUserQuestion,
    /// `exit_plan`, registered in plan mode.
    ExitPlan,
    /// `generate_image`, registered when its endpoint is configured.
    GenerateImage,
    /// `edit_image`, registered when its endpoint is configured.
    EditImage,
    /// `generate_speech`, registered when its endpoint is configured.
    GenerateSpeech,
    /// `generate_music`, registered when its endpoint is configured.
    GenerateMusic,
    /// `mcp_resource`, registered while a live MCP server has resources.
    McpResource,
}

impl ToolId {
    /// The real name the tool registers under.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Shell => "shell",
            Self::Grep => "grep",
            Self::Find => "find",
            Self::Ls => "ls",
            Self::WebFetch => "web_fetch",
            Self::WebSearch => "web_search",
            Self::TodoList => "todo_list",
            Self::Agent => AGENT_TOOL,
            Self::Swarm => SWARM_TOOL,
            Self::SendMessage => MAILBOX_TOOL,
            Self::AskUserQuestion => ASK_USER_QUESTION_TOOL,
            Self::ExitPlan => EXIT_PLAN_TOOL,
            Self::GenerateImage => GENERATE_IMAGE_TOOL,
            Self::EditImage => EDIT_IMAGE_TOOL,
            Self::GenerateSpeech => GENERATE_SPEECH_TOOL,
            Self::GenerateMusic => GENERATE_MUSIC_TOOL,
            Self::McpResource => kage_mcp::RESOURCE_TOOL,
        }
    }

    /// The host's own tool with this identity, without registering
    /// anything. `None` when `tools` was taken without it, whatever a
    /// plugin registers, overrides or renames in a live session.
    pub(crate) fn native(self, tools: &NativeTools) -> Option<&Arc<dyn Tool>> {
        tools.0.iter().find(|tool| tool.name() == self.name())
    }

    fn settings(self, config: &Config) -> Settings<'_> {
        let tools = &config.tools;
        let toggle = || tools.toggles().remove(self.name()).unwrap_or_default();
        match self {
            Self::Read => Settings::Read(&tools.read),
            Self::Edit => Settings::Edit(&tools.edit),
            Self::Shell => Settings::Shell {
                tool: &tools.shell,
                process: &config.shell,
            },
            Self::Grep => Settings::Grep(&tools.grep),
            Self::Find => Settings::Listing(&tools.find),
            Self::Ls => Settings::Listing(&tools.ls),
            Self::WebFetch => Settings::WebFetch(&tools.web_fetch),
            Self::WebSearch => Settings::WebSearch(&tools.web_search),
            Self::GenerateImage => Settings::Media(&tools.generate_image),
            Self::EditImage => Settings::Media(&tools.edit_image),
            Self::GenerateSpeech => Settings::Speech(&tools.generate_speech),
            Self::GenerateMusic => Settings::Media(&tools.generate_music),
            Self::Agent | Self::Swarm => Settings::Delegation {
                toggle: toggle(),
                limits: &config.agents,
            },
            Self::Write
            | Self::TodoList
            | Self::SendMessage
            | Self::AskUserQuestion
            | Self::ExitPlan
            | Self::McpResource => Settings::Toggle(toggle()),
        }
    }
}

/// Tools taken straight from the host's own constructors. A session's
/// registry also holds plugin and MCP tools under names of their
/// choosing, so no constructor here accepts one.
#[derive(Clone, Debug)]
pub(crate) struct NativeTools(Vec<Arc<dyn Tool>>);

impl NativeTools {
    /// The tools every session starts with, as `config` sets them up.
    pub(crate) fn base(config: &Config) -> Self {
        Self::of(&configured_registry(&config.tools, &config.shell))
    }

    /// The media tools whose tables resolve with the keys in `store`.
    /// `sink` hears about the others.
    pub(crate) fn media(config: &Config, store: &AuthStore, sink: &SharedHostLog) -> Self {
        let mut tools = ToolRegistry::new();
        register_media_tools(&mut tools, config, store, sink);
        Self::of(&tools)
    }

    /// The tools a run of `session` adds to the session's own, before
    /// `tools` turns any of them off.
    pub(super) fn per_run(
        session: &Session,
        id: SessionId,
        tx: &mpsc::Sender<Input>,
        question: Option<Arc<QuestionTool>>,
    ) -> Self {
        Self(per_run_tools(session, id, tx, question))
    }

    /// The resource tool of `servers`, when a live one has resources.
    pub(crate) fn mcp(servers: &McpManager) -> Self {
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        if let Some(tool) = servers.resource_tool() {
            tools.push(Arc::new(tool));
        }
        Self(tools)
    }

    /// These tools and `more`.
    #[must_use]
    pub(crate) fn with(mut self, more: Self) -> Self {
        self.0.extend(more.0);
        self
    }

    /// The real name of each tool.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|tool| tool.name())
    }

    /// Every tool of `registry`, which must be one the host just built.
    fn of(registry: &ToolRegistry) -> Self {
        let tools = registry.names().filter_map(|name| registry.get(name));
        Self(tools.cloned().collect())
    }
}

/// A built-in slash command, held as its entry in [`BUILTIN_COMMANDS`].
/// Aliases and subcommands belong to that entry and have no identity of
/// their own.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CommandId(&'static CommandSpec);

impl CommandId {
    /// The built-in command `name` invokes, by primary name or alias.
    /// `None` for plugin commands, MCP prompts, skills and unknown names.
    pub(crate) fn find(name: &str) -> Option<Self> {
        find_builtin_command(name).map(Self)
    }

    /// The native command, with its aliases, arguments and subcommands.
    pub(crate) fn spec(self) -> &'static CommandSpec {
        self.0
    }
}

impl PartialEq for CommandId {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for CommandId {}

/// A built-in status segment, by its name in [`BUILTIN_COMPONENTS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SegmentId(&'static str);

/// A bundled theme, by its name in [`Theme::bundled_names`]. `default`
/// is one of them and shows another one's colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThemeId(&'static str);

/// A hook point, held as its entry in [`KNOWN_EVENTS`]: the event's
/// name, how handlers are called and a summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HookId(&'static (&'static str, &'static str, &'static str));

/// A mode of a session. The vim-style modes that select key mappings
/// ([`kage_core::keymap::Mode`]) are contexts of the editor and not
/// session modes.
///
/// The three kinds are independent flags. Plan mode rides above the
/// permission mode, which returns when planning ends, and swarm mode
/// combines with either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModeId {
    /// A permission mode, held as its entry in [`MODES`]. `--yolo`
    /// opens sessions in the one that allows, so it has no identity of
    /// its own.
    Permission(&'static PermissionMode),
    /// Plan mode.
    Plan,
    /// Swarm mode.
    Swarm,
}

impl ModeId {
    /// The id clients know the mode by.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Permission(mode) => mode.0,
            Self::Plan => PLAN_MODE,
            Self::Swarm => "swarm",
        }
    }
}

/// The definitions embedded in kage, without any a user or project adds.
static BUILTIN_AGENTS: LazyLock<AgentDefs> = LazyLock::new(AgentDefs::builtin);

/// The settings a component takes, as the host types that hold them.
#[derive(Debug)]
pub(crate) enum Settings<'a> {
    /// The component takes no settings.
    None,
    /// `permissions`.
    Permissions(&'a PermissionsConfig),
    /// `tools.read`.
    Read(&'a ReadToolConfig),
    /// `tools.edit`.
    Edit(&'a EditToolConfig),
    /// `tools.grep`.
    Grep(&'a GrepToolConfig),
    /// `tools.find` or `tools.ls`.
    Listing(&'a ListingToolConfig),
    /// The two tables the `shell` tool reads.
    Shell {
        /// `tools.shell`.
        tool: &'a ShellToolConfig,
        /// `shell`: the program and the environment scrub.
        process: &'a ShellConfig,
    },
    /// `tools.web_fetch`.
    WebFetch(&'a WebFetchToolConfig),
    /// `tools.web_search`.
    WebSearch(&'a WebSearchConfig),
    /// The endpoint table of an image or music tool.
    Media(&'a MediaToolConfig),
    /// `tools.generate_speech`.
    Speech(&'a SpeechToolConfig),
    /// `tools.<name>` of a tool without settings of its own.
    Toggle(ToolToggle),
    /// The settings of a tool that starts agents.
    Delegation {
        /// `tools.<name>`.
        toggle: ToolToggle,
        /// `agents`, shared by the delegation tools.
        limits: &'a AgentsConfig,
    },
    /// The arguments and subcommands a slash command accepts.
    Command(&'static CommandSpec),
    /// Whether a keymap action takes an argument.
    Action(&'static ActionDef),
    /// The built-in layout of a slot.
    Slot(Arc<SlotSpec>),
    /// The themes `default` shows, `None` where the config names none.
    Theme {
        /// `ui.theme_dark`, for a dark terminal.
        dark: Option<&'a str>,
        /// `ui.theme_light`, for a light terminal.
        light: Option<&'a str>,
    },
    /// `providers.overrides.<id>`, when the config has it.
    Provider(Option<&'a BuiltinProviderOverride>),
    /// `acp`, which the `acp` provider reads instead.
    Acp(&'a AcpConfig),
    /// What a built-in agent runs with.
    Agent {
        /// The embedded definition, which wins where it sets a value.
        definition: &'static AgentDef,
        /// `agents`, for the values the definition leaves open.
        defaults: &'a AgentsConfig,
    },
}

/// A host service that at most one component may own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Service {
    /// Verdicts on tool calls.
    Approval,
    /// Writes to session recordings and saved settings.
    Persistence,
    /// Access to saved credentials.
    Credentials,
    /// The native client shell.
    RecoveryShell,
    /// The session's task list.
    TodoList,
    /// Questions waiting for the user's answer.
    UserQuestions,
}

/// One catalog entry.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Component {
    /// What the entry describes.
    pub(crate) id: ComponentId,
    /// Components this one cannot do its work without. One that only
    /// some of its uses need is left out.
    pub(crate) requires: &'static [ComponentId],
    /// Services only this component may own.
    pub(crate) owns: &'static [Service],
    /// Whether customization is barred from removing or replacing it.
    pub(crate) protected: bool,
    /// One line telling a model what the component is for.
    pub(crate) note: &'static str,
}

impl Component {
    const fn host(id: ComponentId, owns: &'static [Service], note: &'static str) -> Self {
        Self {
            id,
            requires: &[],
            owns,
            protected: true,
            note,
        }
    }

    const fn tool(
        id: ToolId,
        requires: &'static [ComponentId],
        owns: &'static [Service],
        note: &'static str,
    ) -> Self {
        Self {
            id: ComponentId::Tool(id),
            requires,
            owns,
            protected: false,
            note,
        }
    }

    /// A component that owns no service and may be replaced.
    const fn open(id: ComponentId, requires: &'static [ComponentId], note: &'static str) -> Self {
        Self {
            id,
            requires,
            owns: &[],
            protected: false,
            note,
        }
    }

    fn command(spec: &'static CommandSpec) -> Self {
        Self::open(
            ComponentId::Command(CommandId(spec)),
            required(COMMAND_REQUIRES, spec.name),
            spec.description,
        )
    }

    fn action(def: &'static ActionDef) -> Self {
        Self::open(
            ComponentId::Action(def),
            required(ACTION_REQUIRES, def.name),
            def.doc,
        )
    }

    fn slot(slot: SlotName) -> Self {
        let note = match slot {
            SlotName::Header => "The top row of the terminal UI.",
            SlotName::Footer => "The status rows at the bottom of the terminal UI.",
            SlotName::InputPill => "The upper edge of the input box.",
            SlotName::Start => "The card shown while the conversation is empty.",
            SlotName::Activity => "What the run is doing, on the upper edge of the input box.",
            SlotName::InputStatus => "The lower edge of the input box.",
        };
        Self::open(ComponentId::Slot(slot), &[], note)
    }

    /// `None` for a segment nobody described, which [`Catalog::check`]
    /// then reports as missing.
    fn segment(name: &'static str) -> Option<Self> {
        let note = match name {
            "mark" => "Shows the kage cat on the input box, beside or below the start card.",
            "eyes" => "Shows the eyes of the kage cat, which look around during a run.",
            "brand" => "Shows the name kage, with its version on the start card.",
            "breadcrumb" => "Shows which agent is on screen and how it is doing.",
            "title" => "Shows the session title while no agent is on screen.",
            "model" => "Shows the model in use.",
            "widgets" => "Shows the widgets and status texts plugins set.",
            "search" => "Counts the matches of the open search.",
            "session" => "Shows the session id.",
            "working" => "Spins while a run is in progress.",
            "activity" => "Says what the run is doing.",
            "context" => "Shows how full the context window is.",
            "tokens" => "Shows the tokens used and their cost.",
            "thinking" => "Shows the thinking level.",
            "permission" => "Shows the permission mode.",
            "plan" => "Shows that plan mode is on.",
            "swarm" => "Shows that swarm mode is on.",
            "agents" => "Counts the live agents.",
            "tasks" => "Counts the background shell commands still running.",
            "mode" => "Shows the editor's vim mode, or that shell input is armed.",
            "hint" => "Shows a hint about keys that work now.",
            "cwd" => "Shows the working directory and its branch.",
            "version" => "Shows the kage version.",
            "sessions" => "Lists recent sessions on the start card.",
            "notices" => "Lists startup notices on the start card.",
            _ => return None,
        };
        let id = ComponentId::Segment(SegmentId(name));
        Some(Self::open(id, required(SEGMENT_REQUIRES, name), note))
    }

    /// `None` for a theme nobody described, which [`Catalog::check`]
    /// then reports as missing.
    fn theme(name: &'static str) -> Option<Self> {
        let note = match name {
            "default" => {
                "Shows the theme set for a dark or light terminal, else kage-shadow or kage-dawn."
            }
            "kage-shadow" => "A dark theme with a violet undertone.",
            "kage-dawn" => "A light theme on violet-tinted paper.",
            "kimi-dark" => "A dark theme on neutral grey with a blue accent.",
            "kimi-light" => "A light theme on white.",
            _ => return None,
        };
        Some(Self::open(ComponentId::Theme(ThemeId(name)), &[], note))
    }

    /// `None` for a wire protocol nobody described, which
    /// [`Catalog::check`] then reports as a missing provider.
    fn provider(provider: KnownProvider) -> Option<Self> {
        let note = match provider.api {
            "acp" => "Runs an external ACP agent as the model.",
            "anthropic" => "Serves models over the Anthropic Messages format.",
            "gemini" => "Serves models over the Gemini format.",
            "openai" => "Serves models over the OpenAI Chat Completions format.",
            "openai-responses" => "Serves models over the OpenAI Responses format.",
            _ => return None,
        };
        Some(Self::open(ComponentId::Provider(provider), &[], note))
    }

    /// `None` for an agent nobody described, which [`Catalog::check`]
    /// then reports as missing.
    fn agent(def: &'static AgentDef) -> Option<Self> {
        let note = match def.name.as_str() {
            "general" => "Handles a self-contained task that needs many tool calls.",
            "explore" => "Searches and reads to answer a question and changes nothing.",
            _ => return None,
        };
        Some(Self::open(ComponentId::Agent(def), &[], note))
    }

    /// The descriptions in [`MODES`] are short labels for a client's
    /// picker. These notes also name the limits that outlast a mode.
    fn mode(id: ModeId) -> Self {
        let (requires, note): (&'static [ComponentId], _) = match id {
            ModeId::Permission((_, None, ..)) => (
                GATED,
                "Applies configured rules and session approvals. Plan mode adds its own limits.",
            ),
            ModeId::Permission((_, Some(PermissionAction::Ask), ..)) => (
                GATED,
                "Asks before calls not yet approved for the session. Configured denies refuse.",
            ),
            ModeId::Permission((_, Some(PermissionAction::Allow), ..)) => (
                GATED,
                "Skips prompts, but configured denies and the limits of plan mode still apply.",
            ),
            ModeId::Permission((_, Some(PermissionAction::Deny), ..)) => (
                GATED,
                "Runs only questions, reads, searches and fetches that no configured rule denies.",
            ),
            ModeId::Plan => (
                GATED,
                "Refuses write tools. Asks before commands, which can change things if approved.",
            ),
            ModeId::Swarm => (
                &[],
                "Adds a prompt that asks the model to split work early and delegate it.",
            ),
        };
        Self::open(ComponentId::Mode(id), requires, note)
    }

    /// A stage requires the stages whose output it reads. The summary
    /// comes from the model or from a hook, so no stage requires
    /// [`CompactionStage::Summarize`].
    fn compaction(stage: CompactionStage) -> Self {
        let (requires, note): (&'static [ComponentId], _) = match stage {
            CompactionStage::Split => (
                &[],
                "Splits history into turns to summarize and recent ones to keep.",
            ),
            CompactionStage::Serialize => (
                &[ComponentId::Compaction(CompactionStage::Split)],
                "Writes the turns to summarize as a plain-text transcript.",
            ),
            CompactionStage::Prepare => (
                &[ComponentId::Compaction(CompactionStage::Serialize)],
                "Lets a hook change the summary request or supply the summary.",
            ),
            CompactionStage::Summarize => (
                &[ComponentId::Compaction(CompactionStage::Serialize)],
                "Asks the model for the summary unless a hook supplied it.",
            ),
            CompactionStage::Validate => (
                &[],
                "Refuses a blank summary so history is never dropped for nothing.",
            ),
            CompactionStage::Frame => (
                &[ComponentId::Compaction(CompactionStage::Split)],
                "Wraps the summary and the user's own messages into one message.",
            ),
            CompactionStage::Splice => (
                &[ComponentId::Compaction(CompactionStage::Frame)],
                "Puts the framed message in place of the summarized turns.",
            ),
        };
        Self::open(ComponentId::Compaction(stage), requires, note)
    }

    fn hook(event: &'static (&'static str, &'static str, &'static str)) -> Self {
        Self::open(
            ComponentId::Hook(HookId(event)),
            required(HOOK_REQUIRES, event.0),
            event.2,
        )
    }

    /// The settings `config` gives this component.
    pub(crate) fn settings<'a>(&self, config: &'a Config) -> Settings<'a> {
        match self.id {
            ComponentId::Approval => Settings::Permissions(&config.permissions),
            ComponentId::Slot(slot) => Settings::Slot(default_spec(slot)),
            ComponentId::Theme(ThemeId("default")) => Settings::Theme {
                dark: config.ui.theme_dark.as_deref(),
                light: config.ui.theme_light.as_deref(),
            },
            ComponentId::Persistence
            | ComponentId::CredentialStore
            | ComponentId::RecoveryShell
            | ComponentId::Segment(_)
            | ComponentId::Theme(_)
            | ComponentId::Mode(_)
            | ComponentId::Compaction(_)
            | ComponentId::Hook(_) => Settings::None,
            ComponentId::Tool(id) => id.settings(config),
            ComponentId::Command(id) => Settings::Command(id.spec()),
            ComponentId::Action(def) => Settings::Action(def),
            ComponentId::Provider(provider) if provider.api == "acp" => Settings::Acp(&config.acp),
            ComponentId::Provider(provider) => {
                Settings::Provider(config.providers.overrides.get(provider.id))
            }
            ComponentId::Agent(definition) => Settings::Agent {
                definition,
                defaults: &config.agents,
            },
        }
    }
}

const GATED: &[ComponentId] = &[ComponentId::Approval];
const RECORDED: &[ComponentId] = &[ComponentId::Persistence];
const PLANNING: &[ComponentId] = &[ComponentId::Mode(ModeId::Plan)];
const ON_START: &[ComponentId] = &[ComponentId::Slot(SlotName::Start)];

/// The protected services and the built-in tools. Commands come from
/// [`BUILTIN_COMMANDS`].
static SERVICES_AND_TOOLS: &[Component] = &[
    Component::host(
        ComponentId::Approval,
        &[Service::Approval],
        "Decides whether a tool call runs, asks the user or is refused.",
    ),
    Component::host(
        ComponentId::Persistence,
        &[Service::Persistence],
        "Records sessions and saves settings.",
    ),
    Component::host(
        ComponentId::CredentialStore,
        &[Service::Credentials],
        "Keeps saved credentials for providers, media tools and MCP servers.",
    ),
    Component::host(
        ComponentId::RecoveryShell,
        &[Service::RecoveryShell],
        "Keeps the native quit, cancel and approval controls within the user's reach.",
    ),
    Component::tool(ToolId::Read, GATED, &[], "Reads a file."),
    Component::tool(ToolId::Write, GATED, &[], "Writes a whole file."),
    Component::tool(ToolId::Edit, GATED, &[], "Changes parts of a file."),
    Component::tool(ToolId::Shell, GATED, &[], "Runs a command."),
    Component::tool(ToolId::Grep, GATED, &[], "Searches file contents."),
    Component::tool(ToolId::Find, GATED, &[], "Finds files by name."),
    Component::tool(ToolId::Ls, GATED, &[], "Lists a directory."),
    Component::tool(ToolId::WebFetch, GATED, &[], "Fetches a URL."),
    Component::tool(ToolId::WebSearch, GATED, &[], "Searches the web."),
    Component::tool(
        ToolId::TodoList,
        GATED,
        &[Service::TodoList],
        "Reads and updates the session's task list.",
    ),
    Component::tool(
        ToolId::Agent,
        GATED,
        &[],
        "Starts an agent on one task in a session of its own.",
    ),
    Component::tool(
        ToolId::Swarm,
        GATED,
        &[],
        "Starts one agent per item and collects their results.",
    ),
    Component::tool(
        ToolId::SendMessage,
        GATED,
        &[],
        "Sends a message to another session of the conversation.",
    ),
    Component::tool(
        ToolId::AskUserQuestion,
        GATED,
        &[Service::UserQuestions],
        "Asks the user questions and waits for the answers.",
    ),
    Component::tool(
        ToolId::ExitPlan,
        GATED,
        &[],
        "Presents a plan for the user's review and leaves plan mode.",
    ),
    Component::tool(
        ToolId::GenerateImage,
        GATED,
        &[],
        "Generates an image from a prompt.",
    ),
    Component::tool(
        ToolId::EditImage,
        GATED,
        &[],
        "Changes an image as a prompt describes.",
    ),
    Component::tool(
        ToolId::GenerateSpeech,
        GATED,
        &[],
        "Speaks a text as an audio clip.",
    ),
    Component::tool(
        ToolId::GenerateMusic,
        GATED,
        &[],
        "Generates a song from a prompt.",
    ),
    Component::tool(
        ToolId::McpResource,
        GATED,
        &[],
        "Lists and reads the resources of live MCP servers.",
    ),
];

/// What the items of one category need, by name. An item without a row
/// needs no other component.
type Requirements = &'static [(&'static str, &'static [ComponentId])];

fn required(rows: Requirements, name: &str) -> &'static [ComponentId] {
    rows.iter()
        .find(|(item, _)| *item == name)
        .map(|(_, requires)| *requires)
        .unwrap_or_default()
}

/// Requirements of commands, by primary name.
const COMMAND_REQUIRES: Requirements = &[
    ("undo", RECORDED),
    ("rewind", RECORDED),
    ("restore", RECORDED),
    ("redo", RECORDED),
    ("plan", GATED),
    ("permission", GATED),
    ("login", &[ComponentId::CredentialStore]),
    ("settings", RECORDED),
    ("export", RECORDED),
    ("image", RECORDED),
    ("media", RECORDED),
    ("tree", RECORDED),
    ("clone", RECORDED),
];

/// Requirements of keymap actions.
const ACTION_REQUIRES: Requirements = &[
    ("OpenSessionPicker", RECORDED),
    ("TogglePlanMode", PLANNING),
];

/// Requirements of status segments. Most paint in any slot.
const SEGMENT_REQUIRES: Requirements = &[
    ("mark", ON_START),
    (
        "sessions",
        &[ComponentId::Slot(SlotName::Start), ComponentId::Persistence],
    ),
    ("notices", ON_START),
    ("permission", GATED),
    ("plan", PLANNING),
    ("swarm", &[ComponentId::Mode(ModeId::Swarm)]),
];

/// Requirements of hook points.
const HOOK_REQUIRES: Requirements = &[
    (
        "compact_prepare",
        &[ComponentId::Compaction(CompactionStage::Prepare)],
    ),
    ("permission_mode_select", GATED),
    ("session_before_switch", RECORDED),
    ("session_before_fork", RECORDED),
];

/// The identity, as `<category>:<name>`, of every built-in item that is
/// not a tool or a command. Each category is read from the table the
/// host itself runs on, and the modes from the options clients are
/// offered.
pub(crate) fn native_items() -> Vec<String> {
    fn named<'a>(category: &str, names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let names = names.into_iter();
        names.map(|name| format!("{category}:{name}")).collect()
    }

    [
        named("action", ACTIONS.iter().map(|def| def.name)),
        named("slot", SlotName::ALL.map(SlotName::name)),
        named("segment", BUILTIN_COMPONENTS.iter().copied()),
        named("theme", Theme::bundled_names().iter().copied()),
        named("provider", known_providers().iter().map(|known| known.id)),
        named(
            "agent",
            AgentDefs::builtin().iter().map(|def| def.name.as_str()),
        ),
        named("mode", offered_modes().iter().map(String::as_str)),
        named(
            "compaction",
            CompactionStage::ALL.map(CompactionStage::name),
        ),
        named("hook", KNOWN_EVENTS.iter().map(|(name, ..)| *name)),
    ]
    .concat()
}

/// Why a catalog does not describe the host it was checked against.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CatalogError {
    /// A native item or protected service has no entry.
    #[error("{0} has no catalog entry")]
    Missing(String),
    /// Two entries share an identity.
    #[error("{0} has more than one catalog entry")]
    Duplicate(ComponentId),
    /// An entry leads to no native item.
    #[error("{0} leads to no built-in")]
    Unreachable(ComponentId),
    /// A protected service is marked removable, or another component is
    /// marked protected.
    #[error("{0} has the wrong protection flag")]
    Protection(ComponentId),
    /// An entry requires a component the catalog does not hold.
    #[error("{component} requires {required}, which has no catalog entry")]
    Dependency {
        /// The entry with the requirement.
        component: ComponentId,
        /// The component it names.
        required: ComponentId,
    },
    /// Two entries own the same service.
    #[error("{0:?} has more than one owner")]
    SharedService(Service),
}

/// The components compiled into this build.
#[derive(Clone, Debug)]
pub(crate) struct Catalog {
    components: Vec<Component>,
}

impl Catalog {
    /// Every protected service and built-in item.
    pub(crate) fn builtin() -> Self {
        let modes = MODES.iter().map(ModeId::Permission);
        let modes = modes.chain([ModeId::Plan, ModeId::Swarm]);

        let mut components = SERVICES_AND_TOOLS.to_vec();
        components.extend(BUILTIN_COMMANDS.iter().map(Component::command));
        components.extend(ACTIONS.iter().map(Component::action));
        components.extend(SlotName::ALL.map(Component::slot));
        components.extend(
            BUILTIN_COMPONENTS
                .iter()
                .copied()
                .filter_map(Component::segment),
        );
        components.extend(
            Theme::bundled_names()
                .iter()
                .copied()
                .filter_map(Component::theme),
        );
        components.extend(
            known_providers()
                .into_iter()
                .filter_map(Component::provider),
        );
        components.extend(BUILTIN_AGENTS.iter().filter_map(Component::agent));
        components.extend(modes.map(Component::mode));
        components.extend(CompactionStage::ALL.map(Component::compaction));
        components.extend(KNOWN_EVENTS.iter().map(Component::hook));
        Self { components }
    }

    /// Every entry: services, then tools, then commands, then the other
    /// categories.
    pub(crate) fn components(&self) -> &[Component] {
        &self.components
    }

    /// The entry for `id`.
    pub(crate) fn get(&self, id: ComponentId) -> Option<&Component> {
        self.components.iter().find(|component| component.id == id)
    }

    /// Compare the catalog with the native registries. `tools` must hold
    /// every built-in tool, conditional ones included, and `items` the
    /// identities [`native_items`] reads.
    ///
    /// # Errors
    ///
    /// The first [`CatalogError`] found, missing entries first.
    pub(crate) fn check(
        &self,
        tools: &NativeTools,
        commands: &[CommandSpec],
        items: &[String],
    ) -> Result<(), CatalogError> {
        for name in tools.names() {
            if !self.has(|id| matches!(id, ComponentId::Tool(tool) if tool.name() == name)) {
                return Err(CatalogError::Missing(format!("tool:{name}")));
            }
        }
        self.check_entries(commands, items)?;
        for component in &self.components {
            if let ComponentId::Tool(tool) = component.id
                && tool.native(tools).is_none()
            {
                return Err(CatalogError::Unreachable(component.id));
            }
        }
        Ok(())
    }

    fn has(&self, wanted: impl Fn(ComponentId) -> bool) -> bool {
        self.components.iter().any(|component| wanted(component.id))
    }

    /// The part of [`Self::check`] that needs no registered tool, so it
    /// cannot tell whether every built-in tool has an entry.
    ///
    /// # Errors
    ///
    /// The first [`CatalogError`] found, missing entries first.
    fn check_entries(
        &self,
        commands: &[CommandSpec],
        items: &[String],
    ) -> Result<(), CatalogError> {
        let entries = self.components.iter();
        let names: Vec<String> = entries.map(|entry| entry.id.to_string()).collect();
        for spec in commands {
            if !self.has(|id| matches!(id, ComponentId::Command(c) if std::ptr::eq(c.spec(), spec)))
            {
                return Err(CatalogError::Missing(format!("command:{}", spec.name)));
            }
        }
        if let Some(item) = items.iter().find(|item| !names.contains(item)) {
            return Err(CatalogError::Missing(item.clone()));
        }
        for id in PROTECTED {
            if self.get(id).is_none() {
                return Err(CatalogError::Missing(id.to_string()));
            }
        }
        let mut owned = Vec::new();
        for (index, component) in self.components.iter().enumerate() {
            let id = component.id;
            if names[..index].contains(&names[index]) {
                return Err(CatalogError::Duplicate(id));
            }
            let reachable = match id {
                ComponentId::Command(command) => commands
                    .iter()
                    .any(|spec| std::ptr::eq(spec, command.spec())),
                ComponentId::Tool(_)
                | ComponentId::Approval
                | ComponentId::Persistence
                | ComponentId::CredentialStore
                | ComponentId::RecoveryShell => true,
                ComponentId::Action(_)
                | ComponentId::Slot(_)
                | ComponentId::Segment(_)
                | ComponentId::Theme(_)
                | ComponentId::Provider(_)
                | ComponentId::Agent(_)
                | ComponentId::Mode(_)
                | ComponentId::Compaction(_)
                | ComponentId::Hook(_) => items.contains(&names[index]),
            };
            if !reachable {
                return Err(CatalogError::Unreachable(id));
            }
            if component.protected != PROTECTED.contains(&id) {
                return Err(CatalogError::Protection(id));
            }
            for &required in component.requires {
                if self.get(required).is_none() {
                    return Err(CatalogError::Dependency {
                        component: id,
                        required,
                    });
                }
            }
            for &service in component.owns {
                if owned.contains(&service) {
                    return Err(CatalogError::SharedService(service));
                }
                owned.push(service);
            }
        }
        Ok(())
    }
}
