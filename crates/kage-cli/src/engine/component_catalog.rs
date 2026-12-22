//! Typed catalog of the components compiled into the host: every
//! built-in tool and slash command, and the native services no
//! customization may replace.
//!
//! The catalog is inert data. Reading it registers no tool, runs no
//! command and changes no session. Tools and commands that arrive at run
//! time (plugins, MCP servers, prompts and skills) are not components.

use std::fmt;
use std::sync::{Arc, mpsc};

use kage_core::SessionId;
use kage_core::config::{
    AgentsConfig, Config, EditToolConfig, GrepToolConfig, ListingToolConfig, MediaToolConfig,
    ReadToolConfig, ShellConfig, ShellToolConfig, SpeechToolConfig, ToolToggle, WebFetchToolConfig,
    WebSearchConfig,
};
use kage_core::permissions::PermissionsConfig;
use kage_mcp::McpManager;
use kage_plugin::SharedHostLog;
use kage_tools::{Tool, ToolRegistry, configured_registry};
use kage_tui::command::{BUILTIN_COMMANDS, CommandSpec, find_builtin_command};

use super::media_tool::register_media_tools;
use super::{
    AGENT_TOOL, ASK_USER_QUESTION_TOOL, EDIT_IMAGE_TOOL, EXIT_PLAN_TOOL, GENERATE_IMAGE_TOOL,
    GENERATE_MUSIC_TOOL, GENERATE_SPEECH_TOOL, Input, MAILBOX_TOOL, QuestionTool, SWARM_TOOL,
    Session, per_run_tools,
};
use crate::auth::AuthStore;

#[cfg(test)]
mod tests;

/// Identity of a component. A tool and a command that share a name are
/// different components, and [`fmt::Display`] keeps them apart as
/// `tool:<name>` and `command:<name>`.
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
    /// `[tools]` turns any of them off.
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

/// The settings a component takes, as the host types that hold them.
#[derive(Debug)]
pub(crate) enum Settings<'a> {
    /// The component takes no settings.
    None,
    /// `[permissions]`.
    Permissions(&'a PermissionsConfig),
    /// `[tools.read]`.
    Read(&'a ReadToolConfig),
    /// `[tools.edit]`.
    Edit(&'a EditToolConfig),
    /// `[tools.grep]`.
    Grep(&'a GrepToolConfig),
    /// `[tools.find]` or `[tools.ls]`.
    Listing(&'a ListingToolConfig),
    /// The two tables the `shell` tool reads.
    Shell {
        /// `[tools.shell]`.
        tool: &'a ShellToolConfig,
        /// `[shell]`: the program and the environment scrub.
        process: &'a ShellConfig,
    },
    /// `[tools.web_fetch]`.
    WebFetch(&'a WebFetchToolConfig),
    /// `[tools.web_search]`.
    WebSearch(&'a WebSearchConfig),
    /// The endpoint table of an image or music tool.
    Media(&'a MediaToolConfig),
    /// `[tools.generate_speech]`.
    Speech(&'a SpeechToolConfig),
    /// `[tools.<name>]` of a tool without settings of its own.
    Toggle(ToolToggle),
    /// The settings of a tool that starts agents.
    Delegation {
        /// `[tools.<name>]`.
        toggle: ToolToggle,
        /// `[agents]`, shared by the delegation tools.
        limits: &'a AgentsConfig,
    },
    /// The arguments and subcommands a slash command accepts.
    Command(&'static CommandSpec),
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

    fn command(spec: &'static CommandSpec) -> Self {
        let requires = COMMAND_REQUIRES
            .iter()
            .find(|(name, _)| *name == spec.name)
            .map(|(_, requires)| *requires)
            .unwrap_or_default();
        Self {
            id: ComponentId::Command(CommandId(spec)),
            requires,
            owns: &[],
            protected: false,
            note: spec.description,
        }
    }

    /// The settings `config` gives this component.
    pub(crate) fn settings<'a>(&self, config: &'a Config) -> Settings<'a> {
        match self.id {
            ComponentId::Approval => Settings::Permissions(&config.permissions),
            ComponentId::Persistence
            | ComponentId::CredentialStore
            | ComponentId::RecoveryShell => Settings::None,
            ComponentId::Tool(id) => id.settings(config),
            ComponentId::Command(id) => Settings::Command(id.spec()),
        }
    }
}

const GATED: &[ComponentId] = &[ComponentId::Approval];
const RECORDED: &[ComponentId] = &[ComponentId::Persistence];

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

/// What a command needs, by primary name. A command without a row needs
/// no other component.
const COMMAND_REQUIRES: &[(&str, &[ComponentId])] = &[
    ("undo", RECORDED),
    ("rewind", RECORDED),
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

/// Why a catalog does not describe the host it was checked against.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CatalogError {
    /// A tool, command or protected service has no entry.
    #[error("{0} has no catalog entry")]
    Missing(String),
    /// Two entries share an identity.
    #[error("{0} has more than one catalog entry")]
    Duplicate(ComponentId),
    /// An entry leads to no native tool or command.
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
    /// Every protected service, built-in tool and built-in command.
    pub(crate) fn builtin() -> Self {
        let mut components = SERVICES_AND_TOOLS.to_vec();
        components.extend(BUILTIN_COMMANDS.iter().map(Component::command));
        Self { components }
    }

    /// Every entry: services, then tools, then commands.
    pub(crate) fn components(&self) -> &[Component] {
        &self.components
    }

    /// The entry for `id`.
    pub(crate) fn get(&self, id: ComponentId) -> Option<&Component> {
        self.components.iter().find(|component| component.id == id)
    }

    /// Compare the catalog with the native registries. `tools` must hold
    /// every built-in tool, conditional ones included.
    ///
    /// # Errors
    ///
    /// The first [`CatalogError`] found, missing entries first.
    pub(crate) fn check(
        &self,
        tools: &NativeTools,
        commands: &[CommandSpec],
    ) -> Result<(), CatalogError> {
        let has = |wanted: &dyn Fn(ComponentId) -> bool| {
            self.components.iter().any(|component| wanted(component.id))
        };
        for name in tools.names() {
            if !has(&|id| matches!(id, ComponentId::Tool(tool) if tool.name() == name)) {
                return Err(CatalogError::Missing(format!("tool:{name}")));
            }
        }
        for spec in commands {
            if !has(&|id| matches!(id, ComponentId::Command(c) if std::ptr::eq(c.spec(), spec))) {
                return Err(CatalogError::Missing(format!("command:{}", spec.name)));
            }
        }
        for id in PROTECTED {
            if self.get(id).is_none() {
                return Err(CatalogError::Missing(id.to_string()));
            }
        }
        let mut owned = Vec::new();
        for (index, component) in self.components.iter().enumerate() {
            let id = component.id;
            if self.components[..index].iter().any(|other| other.id == id) {
                return Err(CatalogError::Duplicate(id));
            }
            let reachable = match id {
                ComponentId::Tool(tool) => tool.native(tools).is_some(),
                ComponentId::Command(command) => commands
                    .iter()
                    .any(|spec| std::ptr::eq(spec, command.spec())),
                ComponentId::Approval
                | ComponentId::Persistence
                | ComponentId::CredentialStore
                | ComponentId::RecoveryShell => true,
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
