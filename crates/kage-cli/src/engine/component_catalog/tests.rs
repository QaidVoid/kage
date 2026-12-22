use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Mutex;

use kage_core::keymap::{Rhs, find_action};
use kage_core::options::OptionStore;
use kage_core::protocol::PermissionDecision;
use kage_core::{CancelFlag, Content, ToolCallId};
use kage_loop::{AgentContext, Hooks, LoopConfig};
use kage_mcp::RESOURCE_TOOL;
use kage_plugin::session_plugins::SessionPlugins;
use kage_plugin::{PluginRuntime, SlotSpecs, ThemeResolver};
use kage_provider::ProviderRegistry;
use kage_tools::{ToolContext, builtin_registry};
use kage_tui::theme::{Themes, terminal_light};

use super::*;
use crate::engine::swarm_tool::SWARM_MODE_ON;
use crate::engine::tests::mcp_connection;
use crate::engine::{
    AgentLink, AgentSetup, Background, Bus, Dispatcher, MEDIA_TOOLS, PER_RUN_TOOLS, SessionSpec,
    run_tools,
};
use crate::permissions::{Asker, PermissionGate, PermissionPrompt};
use crate::providers::is_compiled_provider;

fn agents(max_depth: u8) -> AgentSetup {
    let config: Config = toml::from_str(&format!("[agents]\nmax_depth = {max_depth}\n")).unwrap();
    AgentSetup::from_config(AgentDefs::builtin(), &config, Background::Wake)
}

/// A main session a client answers for, with agents and no tool of its
/// own.
fn spec() -> SessionSpec {
    SessionSpec {
        id: SessionId::new(),
        model: "fixture/m".to_owned(),
        cx: AgentContext::new("m", ""),
        initial_usage: None,
        recorder: None,
        tools: ToolRegistry::new(),
        plugins: None,
        gate: PermissionGate::new(PermissionsConfig::default()),
        loop_cfg: LoopConfig::default(),
        mcp: None,
        interactive: true,
        shell: None,
        title: false,
        has_title: false,
        agents: Some(agents(1)),
    }
}

/// An agent of a main session, limited to `tools` when given.
fn link(tools: Option<Vec<String>>) -> AgentLink {
    AgentLink {
        parent: SessionId::new(),
        agent: "general".to_owned(),
        depth: 1,
        batch_id: None,
        report: None,
        background: false,
        lazy_history: None,
        inherited_until: None,
        tools,
        worktree: None,
    }
}

/// A dispatcher that hosts one session and runs nothing.
struct Host {
    dispatcher: Dispatcher,
    id: SessionId,
}

impl Host {
    fn open(spec: SessionSpec, link: Option<AgentLink>) -> Self {
        let id = spec.id;
        let (tx, _) = mpsc::channel();
        let (closed, _) = crossbeam_channel::unbounded();
        let registry = Arc::new(ProviderRegistry::new());
        let mut dispatcher = Dispatcher::new(registry, Arc::new(Bus::new()), tx, closed);
        dispatcher.open(spec, CancelFlag::new(), link, None);
        Self { dispatcher, id }
    }

    /// The default session in plan mode, whose runs add every per-run
    /// tool.
    fn planning() -> Self {
        let host = Self::open(spec(), None);
        host.session().gate.set_plan(true);
        host
    }

    fn session(&self) -> &Session {
        &self.dispatcher.sessions[&self.id]
    }

    /// The registry the session's next run gets.
    fn run(&self) -> ToolRegistry {
        let question = self.dispatcher.question_tool(self.id);
        run_tools(self.session(), self.id, &self.dispatcher.tx, question)
    }

    /// The native tools that run adds.
    fn added(&self) -> NativeTools {
        let question = self.dispatcher.question_tool(self.id);
        NativeTools::per_run(self.session(), self.id, &self.dispatcher.tx, question)
    }
}

/// Every built-in tool, by the code that registers it.
struct Groups {
    base: NativeTools,
    per_run: NativeTools,
    media: NativeTools,
    mcp: NativeTools,
}

impl Groups {
    fn new() -> Self {
        let tables = MEDIA_TOOLS.iter().fold(String::new(), |mut out, name| {
            let _ = write!(
                out,
                "[tools.{name}]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"fixture\"\n"
            );
            out
        });
        let config: Config = toml::from_str(&tables).unwrap();
        let log = kage_plugin::default_host_log();

        let mut servers = McpManager::default();
        servers.adopt("srv", mcp_connection());
        assert!(servers.register_into(&mut ToolRegistry::new()).is_empty());

        Self {
            base: NativeTools::base(&config),
            per_run: Host::planning().added(),
            media: NativeTools::media(&config, &AuthStore::empty(), &log),
            mcp: NativeTools::mcp(&servers),
        }
    }

    fn all(self) -> NativeTools {
        let own = self.base.with(self.per_run);
        own.with(self.media).with(self.mcp)
    }
}

fn native_tools() -> NativeTools {
    Groups::new().all()
}

fn sorted<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut names: Vec<&str> = names.into_iter().collect();
    names.sort_unstable();
    names
}

fn plugin(lua: &str) -> Arc<dyn SessionPlugins> {
    let runtime = PluginRuntime::new().unwrap();
    runtime.eval(lua).unwrap();
    Arc::new(runtime)
}

/// Lua that hands a tool called `name` to `kage.<function>`.
fn lua_tool(function: &str, name: &str) -> String {
    format!(
        "kage.{function}({{ name = '{name}', description = 'plugin', \
         schema = {{ type = 'object' }}, execute = function() return 'x' end }})\n"
    )
}

fn check(catalog: &Catalog, tools: &NativeTools) -> Result<(), CatalogError> {
    catalog.check(tools, BUILTIN_COMMANDS, &native_items())
}

fn category(item: &str) -> &str {
    item.split_once(':').expect("a category and a name").0
}

fn position(catalog: &Catalog, id: ComponentId) -> usize {
    catalog
        .components
        .iter()
        .position(|component| component.id == id)
        .unwrap_or_else(|| panic!("{id} has no entry"))
}

/// What a call meets at the gate.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Runs,
    RunsOnceApproved,
    Refused,
}

/// The gate of a session with the base tools, whose user answers every
/// prompt by allowing the tool for the session.
struct Gated {
    gate: PermissionGate,
    prompts: mpsc::Receiver<String>,
}

impl Gated {
    /// `rules` is the TOML of a config with `[permissions]` tables.
    fn new(rules: &str, mode: Option<PermissionAction>) -> Self {
        let config: Config = toml::from_str(rules).unwrap();
        let (tx, prompts) = mpsc::channel();
        let asker: Asker = Arc::new(move |prompt: PermissionPrompt| {
            let (reply, answer) = crossbeam_channel::bounded(1);
            reply.send(PermissionDecision::AllowSession).ok()?;
            tx.send(prompt.tool).ok()?;
            Some(answer)
        });
        let gate = PermissionGate::new(config.permissions).with_asker(asker);
        gate.set_risks(builtin_registry().risks());
        gate.set_mode(mode);
        Self { gate, prompts }
    }

    fn call(&mut self, tool: &str) -> Verdict {
        let input = serde_json::json!({ "command": "mkdir made" });
        let refusal = self
            .gate
            .before_tool_call(&ToolCallId::new("call"), tool, &input);
        let prompted = self.prompts.try_iter().count() > 0;
        match (refusal, prompted) {
            (Some(_), _) => Verdict::Refused,
            (None, true) => Verdict::RunsOnceApproved,
            (None, false) => Verdict::Runs,
        }
    }
}

/// The entry of a permission mode and the override the mode applies.
fn permission_mode<'a>(
    catalog: &'a Catalog,
    name: &str,
) -> (&'a Component, Option<PermissionAction>) {
    catalog
        .components()
        .iter()
        .find_map(|component| match component.id {
            ComponentId::Mode(ModeId::Permission(mode)) if mode.0 == name => {
                Some((component, mode.1))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("{name} is no permission mode"))
}

/// The `enabled` and `description` pair of a tool's typed settings.
fn toggle(settings: Settings<'_>) -> Option<ToolToggle> {
    let (enabled, description) = match settings {
        Settings::Read(c) => (c.enabled, c.description.clone()),
        Settings::Edit(c) => (c.enabled, c.description.clone()),
        Settings::Grep(c) => (c.enabled, c.description.clone()),
        Settings::Listing(c) => (c.enabled, c.description.clone()),
        Settings::Shell { tool, .. } => (tool.enabled, tool.description.clone()),
        Settings::WebFetch(c) => (c.enabled, c.description.clone()),
        Settings::WebSearch(c) => (c.enabled, c.description.clone()),
        Settings::Media(c) => (c.enabled, c.description.clone()),
        Settings::Speech(c) => (c.endpoint.enabled, c.endpoint.description.clone()),
        Settings::Toggle(toggle) | Settings::Delegation { toggle, .. } => return Some(toggle),
        Settings::None
        | Settings::Permissions(_)
        | Settings::Command(_)
        | Settings::Action(_)
        | Settings::Slot(_)
        | Settings::Theme { .. }
        | Settings::Provider(_)
        | Settings::Acp(_)
        | Settings::Agent { .. } => return None,
    };
    Some(ToolToggle {
        enabled,
        description,
    })
}

#[test]
fn the_catalog_matches_the_native_registries() {
    let groups = Groups::new();
    assert_eq!(
        sorted(groups.base.names()),
        sorted(builtin_registry().names())
    );
    assert_eq!(sorted(groups.per_run.names()), sorted(PER_RUN_TOOLS));
    assert_eq!(
        sorted(groups.media.names()),
        sorted(MEDIA_TOOLS.iter().copied())
    );
    assert_eq!(sorted(groups.mcp.names()), [RESOURCE_TOOL]);

    let tools = groups.all();
    let distinct: BTreeSet<&str> = tools.names().collect();
    assert_eq!(distinct.len(), tools.names().count());
    assert_eq!(check(&Catalog::builtin(), &tools), Ok(()));
}

#[test]
fn a_run_adds_the_tools_its_session_may_use() {
    let host = Host::open(spec(), None);
    let mut ordinary = sorted(PER_RUN_TOOLS);
    ordinary.retain(|name| *name != EXIT_PLAN_TOOL);
    assert_eq!(sorted(host.run().names()), ordinary);
    host.session().gate.set_plan(true);
    assert_eq!(sorted(host.run().names()), sorted(PER_RUN_TOOLS));
    host.session().gate.set_plan(false);
    assert_eq!(sorted(host.run().names()), ordinary);

    let unattended = SessionSpec {
        interactive: false,
        ..spec()
    };
    assert_eq!(
        sorted(Host::open(unattended, None).run().names()),
        sorted([AGENT_TOOL, SWARM_TOOL, MAILBOX_TOOL])
    );
    let without_agents = SessionSpec {
        agents: None,
        ..spec()
    };
    assert_eq!(
        sorted(Host::open(without_agents, None).run().names()),
        [ASK_USER_QUESTION_TOOL]
    );
    let without_nesting = SessionSpec {
        agents: Some(agents(0)),
        ..spec()
    };
    assert_eq!(
        sorted(Host::open(without_nesting, None).run().names()),
        sorted([MAILBOX_TOOL, ASK_USER_QUESTION_TOOL])
    );

    let child = Host::open(spec(), Some(link(None)));
    assert_eq!(sorted(child.run().names()), [MAILBOX_TOOL]);
    let limited = Host::open(spec(), Some(link(Some(vec!["read".to_owned()]))));
    assert!(limited.run().is_empty());
}

#[test]
fn a_missing_entry_fails_the_check() {
    let tools = native_tools();
    let catalog = Catalog::builtin();
    let mut categories = BTreeSet::new();
    for (index, component) in catalog.components().iter().enumerate() {
        let mut partial = catalog.clone();
        partial.components.remove(index);
        let name = component.id.to_string();
        categories.insert(category(&name).to_owned());
        assert_eq!(check(&partial, &tools), Err(CatalogError::Missing(name)));
    }
    let expected = [
        "action",
        "agent",
        "command",
        "compaction",
        "hook",
        "host",
        "mode",
        "provider",
        "segment",
        "slot",
        "theme",
        "tool",
    ];
    assert!(categories.iter().eq(expected), "{categories:?}");
}

#[test]
fn a_native_item_the_catalog_does_not_know_fails_the_check() {
    let tools = native_tools();
    let catalog = Catalog::builtin();
    let items = native_items();
    let categories: BTreeSet<&str> = items.iter().map(|item| category(item)).collect();
    for name in categories {
        let mut more = items.clone();
        more.push(format!("{name}:fixture"));
        assert_eq!(
            catalog.check(&tools, BUILTIN_COMMANDS, &more),
            Err(CatalogError::Missing(format!("{name}:fixture")))
        );

        let mut fewer = items.clone();
        fewer.retain(|item| category(item) != name);
        let Err(CatalogError::Unreachable(id)) = catalog.check(&tools, BUILTIN_COMMANDS, &fewer)
        else {
            panic!("the {name} entries lead nowhere");
        };
        assert_eq!(category(&id.to_string()), name);
    }
}

#[test]
fn a_flipped_protection_flag_fails_the_check() {
    let tools = native_tools();
    let catalog = Catalog::builtin();
    for id in PROTECTED {
        assert!(catalog.get(id).is_some_and(|c| c.protected), "{id}");
    }
    for index in 0..catalog.components().len() {
        let mut flipped = catalog.clone();
        let component = &mut flipped.components[index];
        component.protected = !component.protected;
        let id = component.id;
        assert_eq!(check(&flipped, &tools), Err(CatalogError::Protection(id)));
    }
}

#[test]
fn inconsistent_entries_fail_the_check() {
    let tools = native_tools();
    let catalog = Catalog::builtin();
    let read = ComponentId::Tool(ToolId::Read);
    let exit_plan = ComponentId::Tool(ToolId::ExitPlan);

    let mut twice = catalog.clone();
    twice.components.push(*catalog.get(read).unwrap());
    assert_eq!(check(&twice, &tools), Err(CatalogError::Duplicate(read)));

    let mut shared = catalog.clone();
    let at = position(&shared, read);
    shared.components[at].owns = &[Service::TodoList];
    assert_eq!(
        check(&shared, &tools),
        Err(CatalogError::SharedService(Service::TodoList))
    );

    let mut fewer = tools.clone();
    fewer.0.retain(|tool| tool.name() != EXIT_PLAN_TOOL);
    assert_eq!(
        check(&catalog, &fewer),
        Err(CatalogError::Unreachable(exit_plan))
    );

    let mut dangling = catalog.clone();
    let at = position(&dangling, read);
    dangling.components[at].requires = &[ComponentId::Tool(ToolId::ExitPlan)];
    assert_eq!(check(&dangling, &tools), Ok(()));
    let at = position(&dangling, exit_plan);
    dangling.components.remove(at);
    assert_eq!(
        check(&dangling, &fewer),
        Err(CatalogError::Dependency {
            component: read,
            required: exit_plan,
        })
    );
}

#[test]
fn nothing_requires_a_component_it_works_without() {
    let catalog = Catalog::builtin();
    let command = |name: &str| {
        let id = CommandId::find(name).unwrap_or_else(|| panic!("{name} is no command"));
        catalog.get(ComponentId::Command(id)).unwrap().requires
    };
    for name in ["swarm", "todo_list", "todos", "mcp"] {
        assert!(command(name).is_empty(), "{name}");
    }
    assert_eq!(command("plan"), [ComponentId::Approval]);

    for id in [
        ToolId::GenerateImage,
        ToolId::EditImage,
        ToolId::GenerateSpeech,
        ToolId::GenerateMusic,
    ] {
        let tool = catalog.get(ComponentId::Tool(id)).unwrap();
        assert_eq!(tool.requires, [ComponentId::Approval], "{}", id.name());
    }
}

/// Swarm mode only adds a prompt, which reaches the model whether or
/// not the session has the `swarm` tool.
#[test]
fn swarm_mode_works_without_the_swarm_tool() {
    let without_agents = SessionSpec {
        agents: None,
        ..spec()
    };
    let mut host = Host::open(without_agents, None);
    host.dispatcher.set_swarm_mode(host.id, true);
    assert!(host.run().get(SWARM_TOOL).is_none());
    assert!(host.session().state.swarm);
    let prompts = &host.session().pending_history;
    assert!(matches!(
        prompts[0].content.as_slice(),
        [Content::Text { text }] if text == SWARM_MODE_ON
    ));

    let catalog = Catalog::builtin();
    let mode = catalog.get(ComponentId::Mode(ModeId::Swarm)).unwrap();
    assert!(mode.requires.is_empty());
}

#[test]
fn a_typed_tool_selection_runs_the_native_tool() {
    let tools = native_tools();
    let cancel = CancelFlag::new();
    let cx = ToolContext::new(Path::new("."), &cancel);
    let tool = ToolId::McpResource
        .native(&tools)
        .expect("the fixture server has resources");
    let run = |input| tool.execute(input, &cx).unwrap().text;

    let listed = run(serde_json::json!({}));
    assert!(listed.contains("srv"), "{listed}");
    let read = run(serde_json::json!({ "server": "srv", "uri": "test://doc" }));
    assert!(read.contains("doc body"), "{read}");
}

#[test]
fn a_plugin_tool_is_not_selected_for_an_absent_native_one() {
    let lua = [EXIT_PLAN_TOOL, RESOURCE_TOOL]
        .map(|name| lua_tool("register_tool", name))
        .concat();
    let with_plugin = SessionSpec {
        plugins: Some(plugin(&lua)),
        ..spec()
    };
    let host = Host::open(with_plugin, None);
    let live = host.run();
    let no_servers = McpManager::default();
    let native = host.added().with(NativeTools::mcp(&no_servers));
    for id in [ToolId::ExitPlan, ToolId::McpResource] {
        let name = id.name();
        assert_eq!(live.get(name).unwrap().description(), "plugin");
        assert!(id.native(&native).is_none(), "{name}");
    }

    let mut groups = Groups::new();
    groups.mcp = NativeTools::mcp(&no_servers);
    let resource = ComponentId::Tool(ToolId::McpResource);
    assert_eq!(
        check(&Catalog::builtin(), &groups.all()),
        Err(CatalogError::Unreachable(resource))
    );
}

#[test]
fn overrides_and_renames_do_not_change_the_native_selection() {
    let lua = format!(
        "{}{}kage.rename_tool({{ from = 'impostor', to = '{RESOURCE_TOOL}' }})\n\
         kage.rename_tool({{ from = 'shell', to = 'run' }})",
        lua_tool("override_tool", "read"),
        lua_tool("register_tool", "impostor"),
    );
    let with_plugin = SessionSpec {
        tools: builtin_registry(),
        plugins: Some(plugin(&lua)),
        ..spec()
    };
    let host = Host::open(with_plugin, None);
    let live = &host.session().tools;
    assert_eq!(live.get("read").unwrap().description(), "plugin");
    assert_eq!(live.get(RESOURCE_TOOL).unwrap().name(), "impostor");
    assert_eq!(live.get("run").unwrap().name(), "shell");

    let native = NativeTools::base(&Config::default()).with(host.added());
    let read = ToolId::Read.native(&native).unwrap();
    assert_ne!(read.description(), "plugin");
    assert_eq!(ToolId::Shell.native(&native).unwrap().name(), "shell");
    assert!(ToolId::McpResource.native(&native).is_none());
}

#[test]
fn a_configured_rename_does_not_lend_an_identity() {
    let tables = "[tools.read]\nenabled = false\n[tools.rename]\ngrep = \"read\"\n";
    let config: Config = toml::from_str(tables).unwrap();
    let live = configured_registry(&config.tools, &config.shell);
    assert_eq!(live.get("read").unwrap().name(), "grep");

    let native = NativeTools::base(&config);
    assert!(ToolId::Read.native(&native).is_none());
    assert_eq!(ToolId::Grep.native(&native).unwrap().name(), "grep");
}

#[test]
fn a_tool_and_a_command_with_one_name_stay_separate() {
    let tools = native_tools();
    let catalog = Catalog::builtin();
    let ids: BTreeSet<String> = catalog
        .components()
        .iter()
        .map(|component| component.id.to_string())
        .collect();
    assert_eq!(ids.len(), catalog.components().len());

    let shared: Vec<&str> = tools
        .names()
        .filter(|name| CommandId::find(name).is_some())
        .collect();
    assert!(!shared.is_empty());
    for name in shared {
        assert!(ids.contains(&format!("tool:{name}")), "{name}");
        assert!(ids.contains(&format!("command:{name}")), "{name}");
    }
}

#[test]
fn session_modes_are_not_key_contexts_or_flags() {
    let catalog = Catalog::builtin();
    let modes: Vec<ModeId> = catalog
        .components()
        .iter()
        .filter_map(|component| match component.id {
            ComponentId::Mode(id) => Some(id),
            _ => None,
        })
        .collect();
    let named = |name: &str| modes.iter().any(|mode| mode.name() == name);
    for context in kage_core::keymap::Mode::ALL {
        assert!(!named(context.as_str()), "{context}");
    }
    assert!(!named("yolo"));

    let allowing: Vec<&str> = modes
        .iter()
        .filter(|mode| {
            matches!(
                mode,
                ModeId::Permission((_, Some(PermissionAction::Allow), ..))
            )
        })
        .map(|mode| mode.name())
        .collect();
    assert_eq!(allowing, ["allow"]);
}

/// Plan mode limits the modes that otherwise run a call unasked, and an
/// approved command runs while it stays on. The notes must not promise
/// a session without prompts or without changes.
#[test]
fn mode_notes_admit_the_limits_of_plan_mode() {
    let catalog = Catalog::builtin();
    let plan = catalog.get(ComponentId::Mode(ModeId::Plan)).unwrap();
    assert_eq!(plan.requires, [ComponentId::Approval]);
    assert!(plan.note.contains("commands"), "{}", plan.note);

    for name in ["default", "allow"] {
        let (mode, action) = permission_mode(&catalog, name);
        let mut session = Gated::new("", action);
        assert_eq!(session.call("write"), Verdict::Runs, "{name}");
        assert_eq!(session.call("shell"), Verdict::Runs, "{name}");

        session.gate.set_plan(true);
        assert_eq!(session.call("write"), Verdict::Refused, "{name}");
        for _ in 0..2 {
            assert_eq!(session.call("shell"), Verdict::RunsOnceApproved, "{name}");
        }
        assert!(session.gate.plan(), "{name}");
        let note = mode.note.to_lowercase();
        assert!(note.contains("plan mode"), "{name}: {note}");
    }
}

#[test]
fn mode_notes_admit_configured_denies_and_session_approvals() {
    let catalog = Catalog::builtin();
    let rules = "[permissions.tools.grep]\ndefault = \"deny\"\n";
    for name in ["default", "ask", "allow", "deny"] {
        let (mode, action) = permission_mode(&catalog, name);
        assert_eq!(mode.requires, [ComponentId::Approval], "{name}");
        let mut session = Gated::new(rules, action);
        assert_eq!(session.call("grep"), Verdict::Refused, "{name}");
        let note = mode.note.to_lowercase();
        assert!(note.contains("configured"), "{name}: {note}");
    }

    let (ask, action) = permission_mode(&catalog, "ask");
    let mut session = Gated::new(rules, action);
    assert_eq!(session.call("shell"), Verdict::RunsOnceApproved);
    assert_eq!(session.call("shell"), Verdict::Runs);
    assert!(ask.note.contains("approved"), "{}", ask.note);

    let (deny, action) = permission_mode(&catalog, "deny");
    session.gate.set_mode(action);
    assert_eq!(session.call("shell"), Verdict::Refused);
    assert_eq!(session.call("read"), Verdict::Runs);
    assert!(deny.note.contains("reads"), "{}", deny.note);
}

#[test]
fn slots_take_their_built_in_layout() {
    let config = Config::default();
    let catalog = Catalog::builtin();
    let unset = SlotSpecs::default();
    for slot in SlotName::ALL {
        let component = catalog.get(ComponentId::Slot(slot)).unwrap();
        let Settings::Slot(layout) = component.settings(&config) else {
            panic!("{} takes a layout", slot.name());
        };
        assert_eq!(layout, unset.get(slot), "{}", slot.name());
        let rows = if slot == SlotName::Footer { 2 } else { 0 };
        assert_eq!(layout.rows.len(), rows, "{}", slot.name());
    }
}

/// The resolver has no themes directory, so it reads no file. It shows
/// the theme for the background this process assumes, and the palettes
/// of both picks are checked by name.
#[test]
fn the_default_theme_takes_a_theme_for_each_background() {
    let catalog = Catalog::builtin();
    let entry = catalog.get(ComponentId::Theme(ThemeId("default"))).unwrap();
    assert!(entry.requires.is_empty());

    for (dark, light) in [
        (None, None),
        (Some("kimi-dark"), None),
        (None, Some("kimi-light")),
        (Some("kimi-dark"), Some("kimi-light")),
    ] {
        let mut config = Config::default();
        config.ui.theme_dark = dark.map(str::to_owned);
        config.ui.theme_light = light.map(str::to_owned);
        let Settings::Theme {
            dark: on_dark,
            light: on_light,
        } = entry.settings(&config)
        else {
            panic!("default takes a theme for each background");
        };
        assert_eq!((on_dark, on_light), (dark, light));

        let on_dark = on_dark.unwrap_or("kage-shadow");
        let on_light = on_light.unwrap_or("kage-dawn");
        assert!(!Theme::by_name(on_dark).bg_is_light(), "{on_dark}");
        assert!(Theme::by_name(on_light).bg_is_light(), "{on_light}");

        let (options, errors) = OptionStore::from_config(&config);
        assert!(errors.is_empty());
        let themes = Themes::new(None).with_options(Arc::new(Mutex::new(options)));
        let shown = if terminal_light() { on_light } else { on_dark };
        assert_eq!(themes.groups("default"), themes.groups(shown));
    }
}

#[test]
fn only_the_default_theme_takes_settings() {
    let config = Config::default();
    for component in Catalog::builtin().components() {
        if let ComponentId::Theme(id) = component.id {
            let takes_none = matches!(component.settings(&config), Settings::None);
            assert_eq!(takes_none, id.0 != "default", "{}", id.0);
        }
    }
}

/// A bundled name [`Theme::by_name`] did not know would show the
/// default palette.
#[test]
fn every_theme_entry_leads_to_its_own_palette() {
    for component in Catalog::builtin().components() {
        if let ComponentId::Theme(id) = component.id {
            assert_eq!(Theme::by_name(id.0).name, id.0);
        }
    }
}

#[test]
fn providers_read_the_table_that_configures_them() {
    let tables = "[providers.openai]\nbase_url = \"http://127.0.0.1:1\"\n\
                  [providers.groq]\nbase_url = \"http://127.0.0.1:2\"\n";
    let config: Config = toml::from_str(tables).unwrap();
    let mut configured = Vec::new();
    for component in Catalog::builtin().components() {
        let ComponentId::Provider(provider) = component.id else {
            continue;
        };
        assert!(is_compiled_provider(provider.id), "{}", provider.id);
        match component.settings(&config) {
            Settings::Acp(acp) => {
                assert!(!provider.overridable, "{}", provider.id);
                assert!(std::ptr::eq(acp, &raw const config.acp));
            }
            Settings::Provider(table) => {
                assert!(provider.overridable, "{}", provider.id);
                configured.extend(table.map(|t| (provider.id, t.base_url.as_deref())));
            }
            other => panic!("{} takes {other:?}", provider.id),
        }
    }
    assert_eq!(
        configured,
        [
            ("openai", Some("http://127.0.0.1:1")),
            ("groq", Some("http://127.0.0.1:2")),
        ]
    );
}

#[test]
fn agents_run_with_their_definition_and_the_agent_defaults() {
    let config: Config = toml::from_str("[agents]\nmax_turns = 7\n").unwrap();
    let native = AgentDefs::builtin();
    for component in Catalog::builtin().components() {
        let ComponentId::Agent(agent) = component.id else {
            continue;
        };
        match component.settings(&config) {
            Settings::Agent {
                definition,
                defaults,
            } => {
                assert_eq!(native.get(&agent.name), Some(definition));
                assert_eq!(defaults, &config.agents);
                assert_eq!(defaults.max_turns, 7);
            }
            other => panic!("{} takes {other:?}", agent.name),
        }
    }
}

/// The argument each action takes is what a key mapping to it accepts.
#[test]
fn actions_take_the_argument_their_mappings_accept() {
    let config = Config::default();
    for component in Catalog::builtin().components() {
        let ComponentId::Action(action) = component.id else {
            continue;
        };
        let name = action.name;
        let Settings::Action(def) = component.settings(&config) else {
            panic!("{name} takes an action definition");
        };
        assert_eq!(find_action(name), Some(def));
        assert_eq!(Rhs::action(name, Some(1)).is_ok(), def.arg, "{name}");
        assert_eq!(Rhs::action(name, None).is_ok(), !def.arg, "{name}");
    }
}

#[test]
fn the_recovery_shell_is_not_the_shell_tool() {
    let catalog = Catalog::builtin();
    let config: Config = toml::from_str("[tools.shell]\nenabled = false\n").unwrap();
    let recovery = catalog.get(ComponentId::RecoveryShell).unwrap();
    let shell = catalog.get(ComponentId::Tool(ToolId::Shell)).unwrap();
    assert!(recovery.protected && !shell.protected);
    assert!(matches!(recovery.settings(&config), Settings::None));
    assert!(!toggle(shell.settings(&config)).unwrap().enabled);
}

/// Each tool gets a table of its own, so an entry that read another
/// tool's settings would show the wrong description.
#[test]
fn each_tool_reads_its_own_settings() {
    let catalog = Catalog::builtin();
    let tools = native_tools();
    let mut tables = String::from("[agents]\nmax_depth = 3\n[shell]\nprogram = \"fish\"\n");
    for name in tools.names() {
        let _ = write!(
            tables,
            "[tools.{name}]\nenabled = false\ndescription = \"{name} fixture\"\n"
        );
    }
    let config: Config = toml::from_str(&tables).unwrap();
    for component in catalog.components() {
        let ComponentId::Tool(id) = component.id else {
            assert_eq!(toggle(component.settings(&config)), None);
            continue;
        };
        let expected = ToolToggle {
            enabled: false,
            description: Some(format!("{} fixture", id.name())),
        };
        assert_eq!(toggle(component.settings(&config)), Some(expected));
        match component.settings(&config) {
            Settings::Shell { process, .. } => {
                assert_eq!(process.program.as_deref(), Some("fish"));
            }
            Settings::Delegation { limits, .. } => assert_eq!(limits.max_depth, 3),
            _ => {}
        }
    }
}

#[test]
fn approval_reads_the_permission_rules() {
    let config: Config = toml::from_str("[permissions.mcp]\nsrv = \"deny\"\n").unwrap();
    let catalog = Catalog::builtin();
    let approval = catalog.get(ComponentId::Approval).unwrap();
    let Settings::Permissions(rules) = approval.settings(&config) else {
        panic!("approval takes the permission rules");
    };
    assert_eq!(rules, &config.permissions);
}

#[test]
fn aliases_and_subcommands_are_reached_through_their_command() {
    fn assert_nested(spec: &CommandSpec) {
        for sub in spec.subcommands {
            for name in sub.names() {
                let found = spec.subcommand(name).expect("a nested command");
                assert!(std::ptr::eq(found, sub), "{} {name}", spec.name);
            }
            assert_nested(sub);
        }
    }

    let config = Config::default();
    let catalog = Catalog::builtin();
    for native in BUILTIN_COMMANDS {
        for name in native.names() {
            let id = CommandId::find(name).expect("a built-in command");
            let component = catalog.get(ComponentId::Command(id)).unwrap();
            let Settings::Command(spec) = component.settings(&config) else {
                panic!("{name} takes a command spec");
            };
            assert!(std::ptr::eq(spec, native), "{name}");
        }
        assert_nested(native);
    }
}

#[test]
fn dynamic_names_are_not_builtin_commands() {
    for name in ["srv:greet", "srv__t", "mcp restart", "restart"] {
        assert!(CommandId::find(name).is_none(), "{name}");
    }
}

/// A row whose item was renamed would silently drop its requirements.
#[test]
fn every_requirement_row_names_a_builtin() {
    for (name, _) in COMMAND_REQUIRES {
        let command = CommandId::find(name).unwrap_or_else(|| panic!("{name} is no command"));
        assert_eq!(command.spec().name, *name);
    }
    let items = native_items();
    for (category, rows) in [
        ("action", ACTION_REQUIRES),
        ("segment", SEGMENT_REQUIRES),
        ("hook", HOOK_REQUIRES),
    ] {
        for (name, _) in rows {
            let item = format!("{category}:{name}");
            assert!(items.contains(&item), "{item}");
        }
    }
}

#[test]
fn every_note_is_one_short_line() {
    for component in Catalog::builtin().components() {
        let note = component.note;
        assert!(!note.trim().is_empty(), "{}", component.id);
        assert!(!note.contains('\n'), "{}: {note}", component.id);
        assert!(note.len() <= 100, "{}: {note}", component.id);
    }
}
