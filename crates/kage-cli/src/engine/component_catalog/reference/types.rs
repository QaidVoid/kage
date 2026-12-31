//! The Stav types that hold the settings of the built-in components.

use kage_plugin::slots::BUILTIN_COMPONENTS;

use super::settings::NO_SETTINGS;

/// A Stav type and its description.
#[derive(Clone, Copy, Debug)]
pub(super) struct TypeDecl {
    /// The name of the type.
    pub(super) name: &'static str,
    /// What the type describes, in one line.
    pub(super) doc: &'static str,
    /// What its values look like.
    pub(super) shape: Shape,
}

/// What the values of a [`TypeDecl`] look like.
#[derive(Clone, Copy, Debug)]
pub(super) enum Shape {
    /// A struct with these fields.
    Struct(&'static [Field]),
    /// A sum type with these variants.
    Sum(&'static [Variant]),
    /// One of these strings. It stands in for a sum type where the host
    /// spells a value `none`, which no Stav variant can be called.
    Words(&'static [&'static str]),
    /// A built-in Stav type with a refinement.
    Refined(&'static str),
    /// A whole number in the range of the host option with this name.
    Range(&'static str),
}

/// A field of a struct or of a variant's payload.
#[derive(Clone, Copy, Debug)]
pub(super) struct Field {
    /// The name of the field.
    pub(super) name: &'static str,
    /// Its Stav type.
    pub(super) ty: &'static str,
    /// The Stav value of a field that may be left out. An `Option` needs
    /// none, because Stav fills it with `none`.
    pub(super) default: Option<&'static str>,
    /// What the field is for, in one line.
    pub(super) doc: &'static str,
}

/// A variant of a sum type.
#[derive(Clone, Copy, Debug)]
pub(super) struct Variant {
    /// The name of the variant.
    pub(super) name: &'static str,
    /// The values it carries.
    pub(super) payload: &'static [Field],
    /// What the variant means, in one line.
    pub(super) doc: &'static str,
}

const fn field(name: &'static str, ty: &'static str, doc: &'static str) -> Field {
    Field {
        name,
        ty,
        default: None,
        doc,
    }
}

const fn preset(
    name: &'static str,
    ty: &'static str,
    default: &'static str,
    doc: &'static str,
) -> Field {
    Field {
        name,
        ty,
        default: Some(default),
        doc,
    }
}

const fn variant(name: &'static str, doc: &'static str) -> Variant {
    Variant {
        name,
        payload: &[],
        doc,
    }
}

const ENABLED: Field = field(
    "enabled",
    "Bool",
    "Whether the model is offered the tool at all.",
);
const DESCRIPTION: Field = field(
    "description",
    "Option<Text>",
    "Replaces the description the model reads.",
);
const TIMEOUT_MS: Field = field(
    "timeout_ms",
    "Positive",
    "Milliseconds a call may take unless it says otherwise.",
);
const PROVIDER: Field = field(
    "provider",
    "Option<Str>",
    "The provider whose base URL, key and headers the tool reuses.",
);
const BASE_URL: Field = field(
    "base_url",
    "Option<Str>",
    "The base URL of the endpoint, without the API route.",
);
const API_KEY_ENV: Field = field(
    "api_key_env",
    "Option<Str>",
    "The environment variable that holds the key.",
);
const HEADERS: Field = field(
    "headers",
    "Map<Str, Str>",
    "Extra HTTP headers sent with every request.",
);
const MEDIA_MODEL: Field = field("model", "Option<Str>", "The model asked.");
const TIMEOUT_SECS: Field = field(
    "timeout_secs",
    "Option<CallSeconds>",
    "Seconds one call may take, the whole request included.",
);
const ARGUMENT_NAME: Field = field("name", "Str", "The name shown in completion hints.");
const ARGUMENT_OPTIONAL: Field = field("optional", "Bool", "Whether it can be left out.");
const LEFT: Field = field(
    "left",
    "List<SlotItem>",
    "What is painted from the left edge.",
);
const RIGHT: Field = field(
    "right",
    "List<SlotItem>",
    "What is painted against the right edge.",
);
const SEP: Field = field(
    "sep",
    "Str",
    "Painted between two neighbors that both show something.",
);

/// Every type the settings of a component use.
pub(super) static TYPES: &[TypeDecl] = &[
    TypeDecl {
        name: NO_SETTINGS,
        doc: "The component takes no settings.",
        shape: Shape::Struct(&[]),
    },
    TypeDecl {
        name: "Text",
        doc: "A text that is not blank.",
        shape: Shape::Refined(r#"Str where matches("(?s).*\\S.*")"#),
    },
    TypeDecl {
        name: "Natural",
        doc: "A whole number from zero up.",
        shape: Shape::Refined("Int where 0.."),
    },
    TypeDecl {
        name: "Positive",
        doc: "A whole number from one up.",
        shape: Shape::Refined("Int where 1.."),
    },
    TypeDecl {
        name: "Count",
        doc: "A whole number the host keeps in 32 bits.",
        shape: Shape::Refined("Int where 0..=4294967295"),
    },
    TypeDecl {
        name: "ByteLimit",
        doc: "A number of bytes, at most one gibibyte.",
        shape: Shape::Refined("Int where 1..=1073741824"),
    },
    TypeDecl {
        name: "CallSeconds",
        doc: "Seconds a media call may take, at most one hour.",
        shape: Shape::Refined("Int where 1..=3600"),
    },
    TypeDecl {
        name: "PermissionAction",
        doc: "What happens to a tool call.",
        shape: Shape::Sum(&[
            variant("allow", "It runs without a prompt."),
            variant("ask", "The user decides."),
            variant("deny", "It is refused."),
        ]),
    },
    TypeDecl {
        name: "PermissionMode",
        doc: "How a session treats the calls no rule covers.",
        shape: Shape::Sum(&[
            variant("ask", "Reads run, the rest asks."),
            variant("accept_edits", "Edits inside the project run too."),
            variant(
                "plan",
                "Edits are refused and commands ask until a plan is approved.",
            ),
            variant("dont_ask", "What would ask is refused."),
            variant("bypass", "Everything runs."),
        ]),
    },
    TypeDecl {
        name: "ToolRules",
        doc: "The permission rules of one tool.",
        shape: Shape::Struct(&[
            field(
                "default",
                "Option<PermissionAction>",
                "What happens when no pattern matches. Unset leaves it to the permission mode.",
            ),
            preset(
                "allow",
                "List<Str>",
                "[]",
                "Glob patterns of calls that run without a prompt.",
            ),
            preset(
                "deny",
                "List<Str>",
                "[]",
                "Glob patterns of calls that are refused.",
            ),
        ]),
    },
    TypeDecl {
        name: "Permissions",
        doc: "The rules that judge tool calls.",
        shape: Shape::Struct(&[
            field(
                "mode",
                "Option<PermissionMode>",
                "The mode new sessions start in. Unset means `accept_edits`.",
            ),
            field(
                "tools",
                "Map<Str, ToolRules>",
                "Rules by the real name of a tool.",
            ),
            field(
                "mcp",
                "Map<Str, PermissionAction>",
                "What happens to the tools of an MCP server, by server name or `*` for all.",
            ),
            field(
                "commands",
                "Map<Str, PermissionAction>",
                "What happens to a shell command, by its first words such as `cargo test`.",
            ),
            field(
                "edit",
                "Map<Str, PermissionAction>",
                "What happens to a change of a file, by file or folder such as `docs`.",
            ),
            field(
                "read",
                "Map<Str, PermissionAction>",
                "What happens when a file is read, by file or folder such as `secrets`.",
            ),
            field(
                "hosts",
                "Map<Str, PermissionAction>",
                "What happens when a page is fetched, by site such as `docs.rs`.",
            ),
            field(
                "extra_dirs",
                "List<Str>",
                "Directories outside the working directory that file tools change without asking.",
            ),
        ]),
    },
    TypeDecl {
        name: "ToolToggle",
        doc: "The settings every tool takes.",
        shape: Shape::Struct(&[ENABLED, DESCRIPTION]),
    },
    TypeDecl {
        name: "ReadTool",
        doc: "The settings of the `read` tool.",
        shape: Shape::Struct(&[
            ENABLED,
            DESCRIPTION,
            field(
                "max_bytes",
                "ByteLimit",
                "Bytes one read returns before it is cut.",
            ),
        ]),
    },
    TypeDecl {
        name: "EditTool",
        doc: "The settings of the `edit` tool.",
        shape: Shape::Struct(&[
            ENABLED,
            DESCRIPTION,
            field("max_bytes", "ByteLimit", "Larger files are refused."),
        ]),
    },
    TypeDecl {
        name: "GrepTool",
        doc: "The settings of the `grep` tool.",
        shape: Shape::Struct(&[
            ENABLED,
            DESCRIPTION,
            field(
                "max_matches",
                "Positive",
                "Matches returned unless the call says otherwise.",
            ),
            field(
                "max_line_chars",
                "Positive",
                "Characters kept of one matching line.",
            ),
        ]),
    },
    TypeDecl {
        name: "ListingTool",
        doc: "The settings of a tool that lists files.",
        shape: Shape::Struct(&[
            ENABLED,
            DESCRIPTION,
            field(
                "max_entries",
                "Positive",
                "Entries listed before the output is cut.",
            ),
        ]),
    },
    TypeDecl {
        name: "ShellTool",
        doc: "The limits of the `shell` tool.",
        shape: Shape::Struct(&[
            ENABLED,
            DESCRIPTION,
            TIMEOUT_MS,
            field(
                "max_output_bytes",
                "Positive",
                "Bytes kept of each of stdout and stderr.",
            ),
        ]),
    },
    TypeDecl {
        name: "ShellProcess",
        doc: "How shell commands are run.",
        shape: Shape::Struct(&[
            field(
                "program",
                "Option<Str>",
                "The program that runs commands. Unset means `bash`.",
            ),
            field(
                "scrub_env",
                "List<Str>",
                "Glob patterns of environment variables a command does not see.",
            ),
        ]),
    },
    TypeDecl {
        name: "Shell",
        doc: "Everything the `shell` tool reads.",
        shape: Shape::Struct(&[
            field("tool", "ShellTool", "The limits of the tool."),
            field("process", "ShellProcess", "How its commands are run."),
        ]),
    },
    TypeDecl {
        name: "WebFetchTool",
        doc: "The settings of the `web_fetch` tool.",
        shape: Shape::Struct(&[
            ENABLED,
            DESCRIPTION,
            field(
                "max_bytes",
                "ByteLimit",
                "Body bytes read unless the call says otherwise.",
            ),
            field(
                "max_bytes_limit",
                "ByteLimit",
                "The most a call may ask for.",
            ),
            TIMEOUT_MS,
            field(
                "max_redirects",
                "Count",
                "Redirects followed before the fetch fails.",
            ),
        ]),
    },
    TypeDecl {
        name: "SearchEngine",
        doc: "A search engine the `web_search` tool can ask.",
        shape: Shape::Sum(&[
            variant("duckduckgo", "The results page of DuckDuckGo."),
            variant("searxng", "The JSON API of a SearXNG instance."),
            variant("brave", "The Brave Search API, which needs a key."),
        ]),
    },
    TypeDecl {
        name: "WebSearchTool",
        doc: "The settings of the `web_search` tool.",
        shape: Shape::Struct(&[
            ENABLED,
            DESCRIPTION,
            field("engine", "SearchEngine", "The engine asked."),
            field(
                "url",
                "Option<Str>",
                "The base URL of the SearXNG instance.",
            ),
            field(
                "api_key_env",
                "Option<Str>",
                "The environment variable with the Brave key. Unset means `BRAVE_API_KEY`.",
            ),
            TIMEOUT_MS,
            field(
                "count",
                "Positive",
                "Results returned unless the call says otherwise.",
            ),
            field("max_count", "Positive", "The most a call may ask for."),
        ]),
    },
    TypeDecl {
        name: "MediaTool",
        doc: "The endpoint of an image or music tool, which is offered only once it has one.",
        shape: Shape::Struct(&[
            ENABLED,
            DESCRIPTION,
            PROVIDER,
            BASE_URL,
            API_KEY_ENV,
            HEADERS,
            MEDIA_MODEL,
            TIMEOUT_SECS,
        ]),
    },
    TypeDecl {
        name: "SpeechTool",
        doc: "The endpoint of the speech tool, which is offered only once it has one.",
        shape: Shape::Struct(&[
            ENABLED,
            DESCRIPTION,
            PROVIDER,
            BASE_URL,
            API_KEY_ENV,
            HEADERS,
            MEDIA_MODEL,
            TIMEOUT_SECS,
            field(
                "voice",
                "Option<Str>",
                "The voice asked when a call names none.",
            ),
        ]),
    },
    TypeDecl {
        name: "AgentThinking",
        doc: "The thinking level agents run with.",
        shape: Shape::Sum(&[
            variant("inherit", "The level of the parent."),
            variant("off", "No thinking."),
            variant("minimal", "The smallest effort."),
            variant("low", "Light thinking."),
            variant("medium", "Moderate thinking."),
            variant("high", "Heavy thinking."),
            variant("xhigh", "Heavier than `high`."),
            variant("max", "Heavier than `xhigh`."),
            variant("ultra", "The largest effort."),
        ]),
    },
    TypeDecl {
        name: "AgentDepth",
        doc: "A nesting depth the host allows for agents.",
        shape: Shape::Range("agent_max_depth"),
    },
    TypeDecl {
        name: "RunningAgents",
        doc: "A number of agents the host allows to run at once.",
        shape: Shape::Range("agent_max_running"),
    },
    TypeDecl {
        name: "SwarmItems",
        doc: "A number of items the host allows for one `swarm` call.",
        shape: Shape::Range("swarm_max_items"),
    },
    TypeDecl {
        name: "SwarmMilliseconds",
        doc: "Milliseconds the host allows for one agent of a swarm.",
        shape: Shape::Range("swarm_timeout_ms"),
    },
    TypeDecl {
        name: "AgentTurns",
        doc: "A number of turns the host allows for one run of an agent.",
        shape: Shape::Range("agent_max_turns"),
    },
    TypeDecl {
        name: "AgentSeconds",
        doc: "Seconds the host allows for one run of an agent.",
        shape: Shape::Range("agent_timeout"),
    },
    TypeDecl {
        name: "AgentTokens",
        doc: "A number of tokens the host allows between two prompts.",
        shape: Shape::Range("agent_budget"),
    },
    TypeDecl {
        name: "AgentModel",
        doc: "The model of agents, which is any string but the empty one.",
        shape: Shape::Refined("Str where nonEmpty"),
    },
    TypeDecl {
        name: "AgentLimits",
        doc: "The limits and fallbacks all agents share.",
        shape: Shape::Struct(&[
            field(
                "max_depth",
                "AgentDepth",
                "How deep agents may nest. 0 turns delegation off.",
            ),
            field(
                "max_running",
                "RunningAgents",
                "How many agents run at once.",
            ),
            field(
                "swarm_max_items",
                "SwarmItems",
                "The most items one `swarm` call may run.",
            ),
            field(
                "swarm_timeout_ms",
                "SwarmMilliseconds",
                "Milliseconds one agent of a swarm may run.",
            ),
            field(
                "model",
                "AgentModel",
                "The model of agents that name none, or `inherit` for the parent's.",
            ),
            field(
                "thinking",
                "AgentThinking",
                "The thinking level of agents that name none.",
            ),
            field(
                "max_turns",
                "AgentTurns",
                "Turns one run may take. 0 means no limit.",
            ),
            field(
                "timeout",
                "AgentSeconds",
                "Seconds one run may take. 0 means no limit.",
            ),
            field(
                "budget",
                "AgentTokens",
                "Tokens the agents may use between two prompts. 0 means no limit.",
            ),
        ]),
    },
    TypeDecl {
        name: "Delegation",
        doc: "The settings of a tool that starts agents.",
        shape: Shape::Struct(&[
            field("toggle", "ToolToggle", "The settings every tool takes."),
            field(
                "limits",
                "AgentLimits",
                "The limits of the agents it starts.",
            ),
        ]),
    },
    TypeDecl {
        name: "ArgumentSource",
        doc: "Where the choices of an argument come from at run time.",
        shape: Shape::Sum(&[
            variant("models", "The models of the registered providers."),
            variant("themes", "The bundled and installed themes."),
            variant("sessions", "The sessions that can be resumed."),
            variant("plugin_commands", "The commands plugins registered."),
        ]),
    },
    TypeDecl {
        name: "Argument",
        doc: "An argument of a slash command.",
        shape: Shape::Sum(&[
            Variant {
                name: "rest",
                payload: &[
                    ARGUMENT_NAME,
                    ARGUMENT_OPTIONAL,
                    field("hint", "Str", "The placeholder shown in inline help."),
                ],
                doc: "The rest of the line as free text.",
            },
            Variant {
                name: "choice",
                payload: &[
                    ARGUMENT_NAME,
                    ARGUMENT_OPTIONAL,
                    field("values", "List<Str>", "The accepted values."),
                ],
                doc: "One word from a fixed set.",
            },
            Variant {
                name: "dynamic_choice",
                payload: &[
                    ARGUMENT_NAME,
                    ARGUMENT_OPTIONAL,
                    field("source", "ArgumentSource", "Where the choices come from."),
                ],
                doc: "One word from a set known only at run time.",
            },
            Variant {
                name: "file_path",
                payload: &[ARGUMENT_NAME, ARGUMENT_OPTIONAL],
                doc: "A file path.",
            },
            Variant {
                name: "session_id",
                payload: &[ARGUMENT_NAME, ARGUMENT_OPTIONAL],
                doc: "The id of a session.",
            },
            Variant {
                name: "flag",
                payload: &[ARGUMENT_NAME],
                doc: "A flag that is given or left out.",
            },
        ]),
    },
    TypeDecl {
        name: "Subcommand",
        doc: "A command inside the namespace of another one.",
        shape: Shape::Struct(&[
            field("name", "Str", "The primary name."),
            field("aliases", "List<Str>", "Other names that run it."),
            field("description", "Str", "The line the palette shows."),
            field("args", "List<Argument>", "The arguments, in order."),
        ]),
    },
    TypeDecl {
        name: "Command",
        doc: "What a slash command accepts.",
        shape: Shape::Struct(&[
            field("aliases", "List<Str>", "Other names that run it."),
            field("args", "List<Argument>", "The arguments, in order."),
            field(
                "subcommands",
                "List<Subcommand>",
                "Commands tried before the arguments.",
            ),
        ]),
    },
    TypeDecl {
        name: "Action",
        doc: "What a keymap action accepts.",
        shape: Shape::Struct(&[field(
            "takes_integer",
            "Bool",
            "Whether a mapping must give the action a whole number.",
        )]),
    },
    TypeDecl {
        name: "Segment",
        doc: "The name of a built-in status segment.",
        shape: Shape::Words(BUILTIN_COMPONENTS),
    },
    TypeDecl {
        name: "SlotItem",
        doc: "One thing a slot shows.",
        shape: Shape::Sum(&[
            Variant {
                name: "segment",
                payload: &[field("name", "Segment", "The segment.")],
                doc: "A built-in status segment.",
            },
            Variant {
                name: "span",
                payload: &[
                    field("text", "Str", "The text."),
                    field("hl", "Option<Str>", "The highlight group applied first."),
                    field("fg", "Option<Str>", "The foreground color."),
                    field("bg", "Option<Str>", "The background color."),
                    field("bold", "Bool", "Whether it is bold."),
                    field("dim", "Bool", "Whether it is dim."),
                    field("italic", "Bool", "Whether it is italic."),
                    field("underline", "Bool", "Whether it is underlined."),
                ],
                doc: "A fixed text.",
            },
        ]),
    },
    TypeDecl {
        name: "SlotRow",
        doc: "One row of a slot that stacks several.",
        shape: Shape::Struct(&[LEFT, RIGHT, SEP]),
    },
    TypeDecl {
        name: "Slot",
        doc: "The layout of a slot.",
        shape: Shape::Struct(&[
            LEFT,
            RIGHT,
            SEP,
            field(
                "lines",
                "List<SlotItem>",
                "One item per line, which only the start card uses.",
            ),
            field(
                "rows",
                "List<SlotRow>",
                "Stacked rows, which only the footer uses in place of the other fields.",
            ),
        ]),
    },
    TypeDecl {
        name: "SystemTheme",
        doc: "The themes shown for the background of the terminal.",
        shape: Shape::Struct(&[
            field(
                "dark",
                "Option<Str>",
                "The theme on a dark background. Unset means `kage-shadow`.",
            ),
            field(
                "light",
                "Option<Str>",
                "The theme on a light background. Unset means `kage-dawn`.",
            ),
        ]),
    },
    TypeDecl {
        name: "Effort",
        doc: "A reasoning effort as providers spell it.",
        shape: Shape::Words(&[
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ]),
    },
    TypeDecl {
        name: "Modality",
        doc: "A kind of media.",
        shape: Shape::Sum(&[
            variant("text", "Plain text."),
            variant("image", "Images."),
            variant("pdf", "PDF documents."),
            variant("audio", "Audio."),
            variant("video", "Video."),
        ]),
    },
    TypeDecl {
        name: "ReasoningField",
        doc: "The message field a model reads its own reasoning back from.",
        shape: Shape::Sum(&[
            variant("reasoning_content", "Reasoning as text."),
            variant("reasoning_details", "Reasoning as a list of entries."),
        ]),
    },
    TypeDecl {
        name: "ModelCost",
        doc: "Prices in dollars per million tokens.",
        shape: Shape::Struct(&[
            field("input", "Float", "The price of prompt tokens."),
            field("output", "Float", "The price of completion tokens."),
            field(
                "cache_read",
                "Option<Float>",
                "The price of tokens read from the prompt cache.",
            ),
            field(
                "cache_write",
                "Option<Float>",
                "The price of tokens written to the prompt cache.",
            ),
        ]),
    },
    TypeDecl {
        name: "Model",
        doc: "A model added to a provider, or changes to one it has.",
        shape: Shape::Struct(&[
            field("id", "Str", "The id sent to the endpoint."),
            preset(
                "name",
                "Str",
                "\"\"",
                "The name shown in the picker. Empty keeps the known name or shows the id.",
            ),
            field(
                "context",
                "Option<Natural>",
                "The size of the context window in tokens.",
            ),
            field(
                "max_output",
                "Option<Count>",
                "The most output tokens per turn.",
            ),
            field("reasoning", "Option<Bool>", "Whether the model thinks."),
            preset(
                "efforts",
                "List<Effort>",
                "[]",
                "The efforts the model accepts. Empty when unknown.",
            ),
            preset(
                "input",
                "List<Modality>",
                "[]",
                "The media the model accepts. Empty when unknown.",
            ),
            preset(
                "produces",
                "List<Modality>",
                "[]",
                "The media the model produces. Empty when unknown.",
            ),
            field(
                "interleaved",
                "Option<ReasoningField>",
                "Where the model reads its reasoning back from during a tool loop.",
            ),
            field("cost", "Option<ModelCost>", "What the model costs."),
        ]),
    },
    TypeDecl {
        name: "ProviderOverride",
        doc: "Changes to a built-in provider. What is left out keeps the built-in value.",
        shape: Shape::Struct(&[
            field("base_url", "Option<Str>", "Replaces the base URL."),
            field(
                "api_key_env",
                "Option<Str>",
                "Replaces the environment variable the key is read from.",
            ),
            preset(
                "headers",
                "Map<Str, Str>",
                "{}",
                "Extra HTTP headers sent with every request.",
            ),
            preset(
                "models",
                "List<Model>",
                "[]",
                "Models to change or add, matched by id.",
            ),
            preset(
                "image_generation",
                "Bool",
                "false",
                "Whether `openai` offers its hosted image tool to every model.",
            ),
        ]),
    },
    TypeDecl {
        name: "AgentRules",
        doc: "What an external agent may do with one kind of tool. The rest is denied.",
        shape: Shape::Struct(&[
            preset(
                "allow",
                "List<Str>",
                "[]",
                "Glob patterns of the commands, addresses or files it may use.",
            ),
            preset(
                "deny",
                "List<Str>",
                "[]",
                "Glob patterns that are refused, whatever `allow` says.",
            ),
        ]),
    },
    TypeDecl {
        name: "AcpAgent",
        doc: "How to start one external ACP agent.",
        shape: Shape::Struct(&[
            field("command", "Str", "The program to run."),
            preset("args", "List<Str>", "[]", "Its arguments."),
            preset(
                "env",
                "Map<Str, Str>",
                "{}",
                "Extra environment variables it gets.",
            ),
            preset(
                "permissions",
                "Map<Str, AgentRules>",
                "{}",
                "What it may do as a model, by kind of tool: `read`, `edit`, `delete`, `move`, `search`, `execute`, `think`, `fetch` or `other`.",
            ),
        ]),
    },
    TypeDecl {
        name: "Acp",
        doc: "The external ACP agents that can act as a model.",
        shape: Shape::Struct(&[field("agents", "Map<Str, AcpAgent>", "The agents by name.")]),
    },
    TypeDecl {
        name: "ThinkingLevel",
        doc: "A thinking level.",
        shape: Shape::Sum(&[
            variant("off", "No thinking."),
            variant("minimal", "The smallest effort."),
            variant("low", "Light thinking."),
            variant("medium", "Moderate thinking."),
            variant("high", "Heavy thinking."),
            variant("xhigh", "Heavier than `high`."),
            variant("max", "Heavier than `xhigh`."),
            variant("ultra", "The largest effort."),
        ]),
    },
    TypeDecl {
        name: "Isolation",
        doc: "Where an agent works. `none` is the checkout of its parent.",
        shape: Shape::Words(&["none", "worktree"]),
    },
    TypeDecl {
        name: "AgentDefinition",
        doc: "A built-in agent. What it leaves unset comes from the limits.",
        shape: Shape::Struct(&[
            field(
                "description",
                "Str",
                "What the model reads to pick the agent.",
            ),
            field(
                "tools",
                "Option<List<Str>>",
                "The tools it may use. Unset means all of its parent's.",
            ),
            field("model", "Option<Str>", "The model it runs."),
            field(
                "thinking",
                "Option<ThinkingLevel>",
                "The thinking level it runs with.",
            ),
            field("max_turns", "Option<Count>", "Turns one run may take."),
            field("timeout", "Option<Natural>", "Seconds one run may take."),
            field("isolation", "Isolation", "Where it works."),
            field("body", "Str", "The role text."),
        ]),
    },
    TypeDecl {
        name: "Agent",
        doc: "What a built-in agent runs with.",
        shape: Shape::Struct(&[
            field(
                "definition",
                "AgentDefinition",
                "The embedded definition, which wins where it sets a value.",
            ),
            field(
                "limits",
                "AgentLimits",
                "The values for what the definition leaves unset.",
            ),
        ]),
    },
];
