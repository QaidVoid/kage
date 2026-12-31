//! Host settings as Stav values.
//!
//! Every host type is taken apart field by field, so a field or a variant
//! added to one does not compile until it is given a typed form here.

use std::collections::BTreeMap;

use kage_core::agents::{AgentDef, Isolation};
use kage_core::config::{
    AcpAgent, AcpConfig, AgentsConfig, BuiltinProviderOverride, CustomProviderModel,
    EditToolConfig, GrepToolConfig, ListingToolConfig, MediaToolConfig, ReadToolConfig,
    SearchEngine, ShellConfig, ShellToolConfig, SpeechToolConfig, ToolToggle, WebFetchToolConfig,
    WebSearchConfig,
};
use kage_core::keymap::ActionDef;
use kage_core::permissions::{
    AgentToolRules, PermissionAction, PermissionMode, PermissionsConfig, ToolPermissionRules,
};
use kage_core::{ModelCost, ThinkingLevel};
use kage_plugin::{ChromeSpan, SlotItem, SlotSpec};
use kage_tui::command::{ArgSource, ArgSpec, CommandCategory, CommandSpec};

use super::super::Settings;
use super::literal::{Literal, Record};

/// The Stav type of a component that takes no settings.
pub(super) const NO_SETTINGS: &str = "NoSettings";

/// The Stav type of `settings` and their value.
///
/// # Errors
///
/// Says which part of the settings has no typed form.
pub(super) fn typed(settings: &Settings<'_>) -> Result<(&'static str, Literal), String> {
    let record = match settings {
        Settings::None => record(NO_SETTINGS, []),
        Settings::Permissions(config) => permissions(config),
        Settings::Read(config) => read(config)?,
        Settings::Edit(config) => edit(config)?,
        Settings::Grep(config) => grep(config)?,
        Settings::Listing(config) => listing(config)?,
        Settings::Shell { tool, process } => record(
            "Shell",
            [
                ("tool", Literal::Struct(shell_tool(tool)?)),
                ("process", Literal::Struct(shell_process(process))),
            ],
        ),
        Settings::WebFetch(config) => web_fetch(config)?,
        Settings::WebSearch(config) => web_search(config)?,
        Settings::Media(config) => media(config)?,
        Settings::Speech(config) => speech(config)?,
        Settings::Toggle(toggle) => tool_toggle(toggle),
        Settings::Delegation { toggle, limits } => record(
            "Delegation",
            [
                ("toggle", Literal::Struct(tool_toggle(toggle))),
                ("limits", Literal::Struct(agent_limits(limits)?)),
            ],
        ),
        Settings::Command(spec) => command(spec)?,
        Settings::Action(def) => action(def),
        Settings::Slot(spec) => slot(spec)?,
        Settings::Theme { dark, light } => record(
            "SystemTheme",
            [("dark", optional(*dark)), ("light", optional(*light))],
        ),
        Settings::Provider(table) => {
            let table = table.map(provider).transpose()?;
            let value = table.map_or(Literal::None, Literal::Struct);
            return Ok(("Option<ProviderOverride>", value));
        }
        Settings::Acp(config) => acp(config),
        Settings::Agent {
            definition,
            defaults,
        } => record(
            "Agent",
            [
                ("definition", Literal::Struct(agent_definition(definition)?)),
                ("limits", Literal::Struct(agent_limits(defaults)?)),
            ],
        ),
    };
    Ok((record.ty, Literal::Struct(record)))
}

fn record<const N: usize>(ty: &'static str, fields: [(&'static str, Literal); N]) -> Record {
    Record {
        ty,
        fields: fields.into(),
    }
}

fn variant(ty: &'static str, name: &'static str) -> Literal {
    Literal::Variant(name, record(ty, []))
}

fn text(value: &str) -> Literal {
    Literal::Text(value.to_owned())
}

fn optional(value: Option<&str>) -> Literal {
    value.map_or(Literal::None, text)
}

fn texts<S: AsRef<str>>(values: &[S]) -> Literal {
    Literal::List(values.iter().map(|value| text(value.as_ref())).collect())
}

fn text_map(values: &BTreeMap<String, String>) -> Literal {
    let entries = values.iter();
    Literal::Map(
        entries
            .map(|(key, value)| (key.clone(), text(value)))
            .collect(),
    )
}

fn int(value: impl TryInto<i64>) -> Result<Literal, String> {
    value
        .try_into()
        .map(Literal::Int)
        .map_err(|_| "a number is above the largest Stav integer".to_owned())
}

fn optional_int(value: Option<impl TryInto<i64>>) -> Result<Literal, String> {
    value.map_or(Ok(Literal::None), int)
}

fn float(value: f64) -> Result<Literal, String> {
    if value.is_finite() {
        Ok(Literal::Float(value))
    } else {
        Err("a price is not a finite number".to_owned())
    }
}

fn optional_float(value: Option<f64>) -> Result<Literal, String> {
    value.map_or(Ok(Literal::None), float)
}

fn permissions(config: &PermissionsConfig) -> Record {
    let PermissionsConfig {
        mode,
        tools,
        mcp,
        commands,
        edit,
        read,
        hosts,
        extra_dirs,
    } = config;
    let tools = tools
        .iter()
        .map(|(name, rules)| (name.clone(), Literal::Struct(tool_rules(rules))));
    let mcp = mcp
        .iter()
        .map(|(name, action)| (name.clone(), permission_action(*action)));
    let rules = |rules: &BTreeMap<String, PermissionAction>| {
        let rules = rules.iter();
        Literal::Map(
            rules
                .map(|(rule, action)| (rule.clone(), permission_action(*action)))
                .collect(),
        )
    };
    record(
        "Permissions",
        [
            ("mode", mode.map_or(Literal::None, permission_mode)),
            ("tools", Literal::Map(tools.collect())),
            ("mcp", Literal::Map(mcp.collect())),
            ("commands", rules(commands)),
            ("edit", rules(edit)),
            ("read", rules(read)),
            ("hosts", rules(hosts)),
            ("extra_dirs", texts(extra_dirs)),
        ],
    )
}

fn tool_rules(rules: &ToolPermissionRules) -> Record {
    let ToolPermissionRules {
        default,
        allow,
        deny,
    } = rules;
    record(
        "ToolRules",
        [
            ("default", default.map_or(Literal::None, permission_action)),
            ("allow", texts(allow)),
            ("deny", texts(deny)),
        ],
    )
}

fn permission_mode(mode: PermissionMode) -> Literal {
    let name = match mode {
        PermissionMode::Ask => "ask",
        PermissionMode::AcceptEdits => "accept_edits",
        PermissionMode::Plan => "plan",
        PermissionMode::DontAsk => "dont_ask",
        PermissionMode::Bypass => "bypass",
    };
    variant("PermissionMode", name)
}

fn permission_action(action: PermissionAction) -> Literal {
    let name = match action {
        PermissionAction::Allow => "allow",
        PermissionAction::Ask => "ask",
        PermissionAction::Deny => "deny",
    };
    variant("PermissionAction", name)
}

fn read(config: &ReadToolConfig) -> Result<Record, String> {
    let ReadToolConfig {
        enabled,
        description,
        max_bytes,
    } = config;
    Ok(record(
        "ReadTool",
        [
            ("enabled", Literal::Bool(*enabled)),
            ("description", optional(description.as_deref())),
            ("max_bytes", int(*max_bytes)?),
        ],
    ))
}

fn edit(config: &EditToolConfig) -> Result<Record, String> {
    let EditToolConfig {
        enabled,
        description,
        max_bytes,
    } = config;
    Ok(record(
        "EditTool",
        [
            ("enabled", Literal::Bool(*enabled)),
            ("description", optional(description.as_deref())),
            ("max_bytes", int(*max_bytes)?),
        ],
    ))
}

fn grep(config: &GrepToolConfig) -> Result<Record, String> {
    let GrepToolConfig {
        enabled,
        description,
        max_matches,
        max_line_chars,
    } = config;
    Ok(record(
        "GrepTool",
        [
            ("enabled", Literal::Bool(*enabled)),
            ("description", optional(description.as_deref())),
            ("max_matches", int(*max_matches)?),
            ("max_line_chars", int(*max_line_chars)?),
        ],
    ))
}

fn listing(config: &ListingToolConfig) -> Result<Record, String> {
    let ListingToolConfig {
        enabled,
        description,
        max_entries,
    } = config;
    Ok(record(
        "ListingTool",
        [
            ("enabled", Literal::Bool(*enabled)),
            ("description", optional(description.as_deref())),
            ("max_entries", int(*max_entries)?),
        ],
    ))
}

fn shell_tool(config: &ShellToolConfig) -> Result<Record, String> {
    let ShellToolConfig {
        enabled,
        description,
        timeout_ms,
        max_output_bytes,
    } = config;
    Ok(record(
        "ShellTool",
        [
            ("enabled", Literal::Bool(*enabled)),
            ("description", optional(description.as_deref())),
            ("timeout_ms", int(*timeout_ms)?),
            ("max_output_bytes", int(*max_output_bytes)?),
        ],
    ))
}

fn shell_process(config: &ShellConfig) -> Record {
    let ShellConfig { program, scrub_env } = config;
    record(
        "ShellProcess",
        [
            ("program", optional(program.as_deref())),
            ("scrub_env", texts(scrub_env)),
        ],
    )
}

fn web_fetch(config: &WebFetchToolConfig) -> Result<Record, String> {
    let WebFetchToolConfig {
        enabled,
        description,
        max_bytes,
        max_bytes_limit,
        timeout_ms,
        max_redirects,
    } = config;
    Ok(record(
        "WebFetchTool",
        [
            ("enabled", Literal::Bool(*enabled)),
            ("description", optional(description.as_deref())),
            ("max_bytes", int(*max_bytes)?),
            ("max_bytes_limit", int(*max_bytes_limit)?),
            ("timeout_ms", int(*timeout_ms)?),
            ("max_redirects", int(*max_redirects)?),
        ],
    ))
}

fn web_search(config: &WebSearchConfig) -> Result<Record, String> {
    let WebSearchConfig {
        enabled,
        description,
        engine,
        url,
        api_key_env,
        timeout_ms,
        count,
        max_count,
    } = config;
    let engine = match engine {
        SearchEngine::Duckduckgo => "duckduckgo",
        SearchEngine::Searxng => "searxng",
        SearchEngine::Brave => "brave",
    };
    Ok(record(
        "WebSearchTool",
        [
            ("enabled", Literal::Bool(*enabled)),
            ("description", optional(description.as_deref())),
            ("engine", variant("SearchEngine", engine)),
            ("url", optional(url.as_deref())),
            ("api_key_env", optional(api_key_env.as_deref())),
            ("timeout_ms", int(*timeout_ms)?),
            ("count", int(*count)?),
            ("max_count", int(*max_count)?),
        ],
    ))
}

fn media(config: &MediaToolConfig) -> Result<Record, String> {
    let MediaToolConfig {
        enabled,
        description,
        provider,
        base_url,
        api_key_env,
        headers,
        model,
        timeout_secs,
    } = config;
    Ok(record(
        "MediaTool",
        [
            ("enabled", Literal::Bool(*enabled)),
            ("description", optional(description.as_deref())),
            ("provider", optional(provider.as_deref())),
            ("base_url", optional(base_url.as_deref())),
            ("api_key_env", optional(api_key_env.as_deref())),
            ("headers", text_map(headers)),
            ("model", optional(model.as_deref())),
            ("timeout_secs", optional_int(*timeout_secs)?),
        ],
    ))
}

/// The endpoint and the voice share one table in the host's config, so
/// they share one struct here.
fn speech(config: &SpeechToolConfig) -> Result<Record, String> {
    let SpeechToolConfig { endpoint, voice } = config;
    let mut fields = media(endpoint)?.fields;
    fields.push(("voice", optional(voice.as_deref())));
    Ok(Record {
        ty: "SpeechTool",
        fields,
    })
}

fn tool_toggle(toggle: &ToolToggle) -> Record {
    let ToolToggle {
        enabled,
        description,
    } = toggle;
    record(
        "ToolToggle",
        [
            ("enabled", Literal::Bool(*enabled)),
            ("description", optional(description.as_deref())),
        ],
    )
}

fn agent_limits(config: &AgentsConfig) -> Result<Record, String> {
    let AgentsConfig {
        max_depth,
        max_running,
        swarm_max_items,
        swarm_timeout_ms,
        model,
        thinking,
        max_turns,
        timeout,
        budget,
    } = config;
    let thinking = match thinking.as_str() {
        "inherit" => "inherit",
        level => ThinkingLevel::parse(level)
            .ok_or_else(|| format!("{level} is no thinking level"))?
            .as_str(),
    };
    Ok(record(
        "AgentLimits",
        [
            ("max_depth", int(*max_depth)?),
            ("max_running", int(*max_running)?),
            ("swarm_max_items", int(*swarm_max_items)?),
            ("swarm_timeout_ms", int(*swarm_timeout_ms)?),
            ("model", text(model)),
            ("thinking", variant("AgentThinking", thinking)),
            ("max_turns", int(*max_turns)?),
            ("timeout", int(*timeout)?),
            ("budget", int(*budget)?),
        ],
    ))
}

/// The name and the description are the component's identity and note.
fn command(spec: &CommandSpec) -> Result<Record, String> {
    let CommandSpec {
        name: _,
        aliases,
        description: _,
        category: CommandCategory::Both,
        args,
        subcommands,
    } = spec;
    let subcommands = subcommands
        .iter()
        .map(|spec| subcommand(spec).map(Literal::Struct))
        .collect::<Result<_, _>>()?;
    Ok(record(
        "Command",
        [
            ("aliases", texts(aliases)),
            ("args", Literal::List(args.iter().map(argument).collect())),
            ("subcommands", Literal::List(subcommands)),
        ],
    ))
}

/// Stav types cannot contain themselves, so a subcommand holds no
/// subcommands.
fn subcommand(spec: &CommandSpec) -> Result<Record, String> {
    let CommandSpec {
        name,
        aliases,
        description,
        category: CommandCategory::Both,
        args,
        subcommands,
    } = spec;
    if !subcommands.is_empty() {
        return Err(format!("the subcommand {name} has subcommands of its own"));
    }
    Ok(record(
        "Subcommand",
        [
            ("name", text(name)),
            ("aliases", texts(aliases)),
            ("description", text(description)),
            ("args", Literal::List(args.iter().map(argument).collect())),
        ],
    ))
}

fn argument(spec: &ArgSpec) -> Literal {
    let named = |name: &str, optional: bool| {
        record(
            "Argument",
            [("name", text(name)), ("optional", Literal::Bool(optional))],
        )
    };
    match spec {
        ArgSpec::Rest {
            name,
            optional,
            hint,
        } => {
            let mut payload = named(name, *optional);
            payload.fields.push(("hint", text(hint)));
            Literal::Variant("rest", payload)
        }
        ArgSpec::Choice {
            name,
            values,
            optional,
        } => {
            let mut payload = named(name, *optional);
            payload.fields.push(("values", texts(values)));
            Literal::Variant("choice", payload)
        }
        ArgSpec::DynamicChoice {
            name,
            source,
            optional,
        } => {
            let source = match source {
                ArgSource::Models => "models",
                ArgSource::Themes => "themes",
                ArgSource::Sessions => "sessions",
                ArgSource::PluginCommands => "plugin_commands",
            };
            let mut payload = named(name, *optional);
            let source = variant("ArgumentSource", source);
            payload.fields.push(("source", source));
            Literal::Variant("dynamic_choice", payload)
        }
        ArgSpec::Path { name, optional } => Literal::Variant("file_path", named(name, *optional)),
        ArgSpec::SessionId { name, optional } => {
            Literal::Variant("session_id", named(name, *optional))
        }
        ArgSpec::Flag { name } => {
            Literal::Variant("flag", record("Argument", [("name", text(name))]))
        }
    }
}

/// The name and the description are the component's identity and note.
fn action(def: &ActionDef) -> Record {
    let ActionDef {
        name: _,
        arg,
        doc: _,
    } = def;
    record("Action", [("takes_integer", Literal::Bool(*arg))])
}

fn slot(spec: &SlotSpec) -> Result<Record, String> {
    let SlotSpec {
        left,
        right,
        sep,
        lines,
        rows,
    } = spec;
    let rows = rows
        .iter()
        .map(|row| slot_row(row).map(Literal::Struct))
        .collect::<Result<_, _>>()?;
    Ok(record(
        "Slot",
        [
            ("left", slot_items(left)),
            ("right", slot_items(right)),
            ("sep", text(sep)),
            ("lines", slot_items(lines)),
            ("rows", Literal::List(rows)),
        ],
    ))
}

/// The host reads only `left`, `right` and `sep` of a row.
fn slot_row(spec: &SlotSpec) -> Result<Record, String> {
    let SlotSpec {
        left,
        right,
        sep,
        lines,
        rows,
    } = spec;
    if !lines.is_empty() || !rows.is_empty() {
        return Err("a slot row has lines or rows of its own".to_owned());
    }
    Ok(record(
        "SlotRow",
        [
            ("left", slot_items(left)),
            ("right", slot_items(right)),
            ("sep", text(sep)),
        ],
    ))
}

fn slot_items(items: &[SlotItem]) -> Literal {
    Literal::List(items.iter().map(slot_item).collect())
}

fn slot_item(item: &SlotItem) -> Literal {
    match item {
        SlotItem::Builtin(name) => {
            Literal::Variant("segment", record("SlotItem", [("name", text(name))]))
        }
        SlotItem::Text(span) => {
            let ChromeSpan {
                text: content,
                hl,
                fg,
                bg,
                bold,
                dim,
                italic,
                underline,
            } = span;
            let payload = record(
                "SlotItem",
                [
                    ("text", text(content)),
                    ("hl", optional(hl.as_deref())),
                    ("fg", optional(fg.as_deref())),
                    ("bg", optional(bg.as_deref())),
                    ("bold", Literal::Bool(*bold)),
                    ("dim", Literal::Bool(*dim)),
                    ("italic", Literal::Bool(*italic)),
                    ("underline", Literal::Bool(*underline)),
                ],
            );
            Literal::Variant("span", payload)
        }
    }
}

fn provider(table: &BuiltinProviderOverride) -> Result<Record, String> {
    let BuiltinProviderOverride {
        base_url,
        api_key_env,
        headers,
        models,
        image_generation,
    } = table;
    let models = models
        .iter()
        .map(|entry| model(entry).map(Literal::Struct))
        .collect::<Result<_, _>>()?;
    Ok(record(
        "ProviderOverride",
        [
            ("base_url", optional(base_url.as_deref())),
            ("api_key_env", optional(api_key_env.as_deref())),
            ("headers", text_map(headers)),
            ("models", Literal::List(models)),
            ("image_generation", Literal::Bool(*image_generation)),
        ],
    ))
}

fn model(entry: &CustomProviderModel) -> Result<Record, String> {
    let CustomProviderModel {
        id,
        name,
        context,
        max_output,
        reasoning,
        efforts,
        input,
        produces,
        interleaved,
        cost,
    } = entry;
    let efforts = efforts.iter().map(|effort| text(effort.as_str()));
    let modality = |kind: kage_core::Modality| variant("Modality", kind.as_str());
    let interleaved = interleaved.map(|field| variant("ReasoningField", field.as_str()));
    let cost = cost.as_ref().map(model_cost).transpose()?;
    Ok(record(
        "Model",
        [
            ("id", text(id)),
            ("name", text(name)),
            ("context", optional_int(*context)?),
            ("max_output", optional_int(*max_output)?),
            ("reasoning", reasoning.map_or(Literal::None, Literal::Bool)),
            ("efforts", Literal::List(efforts.collect())),
            ("input", Literal::List(input.iter().map(modality).collect())),
            (
                "produces",
                Literal::List(produces.iter().map(modality).collect()),
            ),
            ("interleaved", interleaved.unwrap_or(Literal::None)),
            ("cost", cost.map_or(Literal::None, Literal::Struct)),
        ],
    ))
}

fn model_cost(cost: &ModelCost) -> Result<Record, String> {
    let ModelCost {
        input,
        output,
        cache_read,
        cache_write,
    } = cost;
    Ok(record(
        "ModelCost",
        [
            ("input", float(*input)?),
            ("output", float(*output)?),
            ("cache_read", optional_float(*cache_read)?),
            ("cache_write", optional_float(*cache_write)?),
        ],
    ))
}

fn acp(config: &AcpConfig) -> Record {
    let AcpConfig { agents } = config;
    let agents = agents
        .iter()
        .map(|(name, agent)| (name.clone(), Literal::Struct(acp_agent(agent))));
    record("Acp", [("agents", Literal::Map(agents.collect()))])
}

fn acp_agent(agent: &AcpAgent) -> Record {
    let AcpAgent {
        command,
        args,
        env,
        permissions,
        withheld: _,
    } = agent;
    let permissions = permissions.iter().map(|(kind, rules)| {
        let AgentToolRules { allow, deny } = rules;
        let rules = record(
            "AgentRules",
            [("allow", texts(allow)), ("deny", texts(deny))],
        );
        (kind.clone(), Literal::Struct(rules))
    });
    record(
        "AcpAgent",
        [
            ("command", text(command)),
            ("args", texts(args)),
            ("env", text_map(env)),
            ("permissions", Literal::Map(permissions.collect())),
        ],
    )
}

/// The name is the component's identity, and a built-in definition has no
/// file and always the same source.
fn agent_definition(def: &AgentDef) -> Result<Record, String> {
    let AgentDef {
        name: _,
        description,
        tools,
        model,
        thinking,
        max_turns,
        timeout,
        isolation,
        body,
        path: _,
        source: _,
    } = def;
    if timeout.is_some_and(|timeout| timeout.subsec_nanos() != 0) {
        return Err("the agent's timeout is not a whole number of seconds".to_owned());
    }
    let isolation = match isolation {
        Isolation::None => "none",
        Isolation::Worktree => "worktree",
    };
    Ok(record(
        "AgentDefinition",
        [
            ("description", text(description)),
            ("tools", tools.as_deref().map_or(Literal::None, texts)),
            ("model", optional(model.as_deref())),
            (
                "thinking",
                thinking.map_or(Literal::None, |level| {
                    variant("ThinkingLevel", level.as_str())
                }),
            ),
            ("max_turns", optional_int(*max_turns)?),
            (
                "timeout",
                optional_int(timeout.map(|timeout| timeout.as_secs()))?,
            ),
            ("isolation", text(isolation)),
            ("body", text(body)),
        ],
    ))
}
