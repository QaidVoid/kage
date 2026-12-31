use std::fmt::Debug;

use clap::Parser as _;
use kage_core::agents::{AgentDef, Isolation};
use kage_core::keymap::ActionDef;
use kage_plugin::{ChromeSpan, SlotItem, SlotSpec};
use kage_tui::command::{ArgSource, ArgSpec, CommandCategory, CommandSpec};
use serde::de::DeserializeOwned;
use serde_json::json;
use stav::{Diagnostics, Evaluated, Host, ImportRoot, Limits, MemoryLoader, RootSpec, Source};

use super::*;
use crate::engine::component_catalog::Settings;

/// An action no other test or native table has.
static FIXTURE: ActionDef = ActionDef {
    name: "Fixture",
    arg: true,
    doc: "Does nothing.",
};

/// Settings that differ from the defaults wherever a component reads the
/// configuration.
const CONFIGURED: &str = r#"
permissions.extra_dirs = ["~/notes"]
permissions.tools.shell.default = "ask"
permissions.tools.lookup.allow = ["git *"]
permissions.tools.shell.deny = ["rm *", "echo \"\#{x}\" \\ *"]
permissions.mcp."*" = "deny"
permissions.mcp.srv = "allow"
permissions.commands."git push" = "ask"
permissions.edit."docs/**" = "allow"
permissions.read.secrets = "deny"
permissions.hosts."docs.rs" = "allow"
shell.program = "fish"
shell.scrub_env = ["SECRET_*"]
agents.max_depth = 3
agents.max_running = 5
agents.swarm_max_items = 6
agents.swarm_timeout_ms = 7000
agents.model = "openai/m"
agents.thinking = "xhigh"
agents.max_turns = 8
agents.timeout = 9
agents.budget = 10
tools.read.enabled = false
tools.read.description = "caf\u{e9}\n\ttab"
tools.read.max_bytes = 11
tools.other.write.enabled = false
tools.other.write.description = "write fixture"
tools.edit.description = "edit fixture"
tools.edit.max_bytes = 12
tools.grep.max_matches = 13
tools.grep.max_line_chars = 14
tools.find.max_entries = 15
tools.ls.max_entries = 16
tools.shell.timeout_ms = 17
tools.shell.max_output_bytes = 18
tools.web_fetch.max_bytes = 19
tools.web_fetch.max_bytes_limit = 20
tools.web_fetch.timeout_ms = 21
tools.web_fetch.max_redirects = 22
tools.web_search.engine = "searxng"
tools.web_search.url = "http://127.0.0.1:1"
tools.web_search.api_key_env = "FIXTURE_KEY"
tools.web_search.timeout_ms = 23
tools.web_search.count = 24
tools.web_search.max_count = 25
tools.other.agent.description = "agent fixture"
tools.generate_image.provider = "openai"
tools.generate_image.base_url = "http://127.0.0.1:2"
tools.generate_image.api_key_env = "FIXTURE_KEY"
tools.generate_image.headers."x-fixture" = "1"
tools.generate_image.model = "fixture"
tools.generate_image.timeout_secs = 26
tools.generate_speech.model = "speech"
tools.generate_speech.timeout_secs = 27
tools.generate_speech.voice = "fixture"
ui.theme_dark = "kimi-dark"
ui.theme_light = "kimi-light"
providers.overrides.openai.base_url = "http://127.0.0.1:3"
providers.overrides.openai.api_key_env = "FIXTURE_KEY"
providers.overrides.openai.headers."x-fixture" = "2"
providers.overrides.openai.image_generation = true
providers.overrides.openai.models = [{ id = "full", name = "Full", context = 28, max_output = 29, reasoning = true, efforts = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"], input = ["text", "image", "pdf", "audio", "video"], produces = ["text"], interleaved = "reasoning_details", cost = { input = 3.0, output = 0.25, cache_read = 1e-07 } }, { id = "bare" }]
acp.agents.fixture.command = "fixture"
acp.agents.fixture.args = ["--flag"]
acp.agents.fixture.env.FIXTURE = "1"
"#;

fn configured() -> Config {
    Config::parse(CONFIGURED).unwrap()
}

fn reference<'a>(config: &Config, types: &'a [TypeDecl]) -> Result<Reference<'a>, ReferenceError> {
    Reference::new(&Catalog::builtin(), &native_items(), config, types)
}

fn builtin_prelude() -> String {
    Artifact::Prelude.render().unwrap()
}

/// Checks and evaluates `source`, the body of `Components`, against
/// `prelude` with the real compiler.
fn evaluate(prelude: &str, source: &str) -> Result<Evaluated, Diagnostics> {
    let mut host = Host::new(MemoryLoader::new().with_file("app/main.stav", source));
    host.prelude.push(Source::new("components.stav", prelude));
    let root = RootSpec::new(
        "Components",
        vec!["app/main.stav".into()],
        vec![ImportRoot::new("app")],
    );
    stav::check(&host, &root)?.eval(&Limits::default())
}

fn setting<'a>(evaluated: &'a Evaluated, id: &str) -> &'a stav::Value {
    let value = evaluated.value().get(id);
    value.unwrap_or_else(|| panic!("{id} has no field"))
}

/// `value` read back into the host type it came from.
#[track_caller]
fn assert_native<T: DeserializeOwned + PartialEq + Debug>(value: &stav::Value, native: &T) {
    assert_eq!(&T::deserialize(value).unwrap(), native);
}

#[track_caller]
fn assert_json(value: &stav::Value, expected: &serde_json::Value) {
    assert_native(value, expected);
}

fn argument_json(spec: &ArgSpec) -> serde_json::Value {
    match spec {
        ArgSpec::Rest {
            name,
            optional,
            hint,
        } => json!({ "rest": { "name": name, "optional": optional, "hint": hint } }),
        ArgSpec::Choice {
            name,
            values,
            optional,
        } => json!({ "choice": { "name": name, "optional": optional, "values": values } }),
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
            json!({ "dynamic_choice": { "name": name, "optional": optional, "source": source } })
        }
        ArgSpec::Path { name, optional } => {
            json!({ "file_path": { "name": name, "optional": optional } })
        }
        ArgSpec::SessionId { name, optional } => {
            json!({ "session_id": { "name": name, "optional": optional } })
        }
        ArgSpec::Flag { name } => json!({ "flag": { "name": name } }),
    }
}

fn arguments_json(specs: &[ArgSpec]) -> serde_json::Value {
    specs.iter().map(argument_json).collect()
}

fn command_json(spec: &CommandSpec) -> serde_json::Value {
    let subcommands: serde_json::Value = spec
        .subcommands
        .iter()
        .map(|sub| {
            json!({
                "name": sub.name,
                "aliases": sub.aliases,
                "description": sub.description,
                "args": arguments_json(sub.args),
            })
        })
        .collect();
    json!({
        "aliases": spec.aliases,
        "args": arguments_json(spec.args),
        "subcommands": subcommands,
    })
}

fn items_json(items: &[SlotItem]) -> serde_json::Value {
    let item = |item: &SlotItem| match item {
        SlotItem::Builtin(name) => json!({ "segment": { "name": name } }),
        SlotItem::Text(span) => json!({ "span": {
            "text": span.text,
            "hl": span.hl,
            "fg": span.fg,
            "bg": span.bg,
            "bold": span.bold,
            "dim": span.dim,
            "italic": span.italic,
            "underline": span.underline,
        } }),
    };
    items.iter().map(item).collect()
}

fn slot_json(spec: &SlotSpec) -> serde_json::Value {
    let rows: serde_json::Value = spec
        .rows
        .iter()
        .map(|row| {
            json!({
                "left": items_json(&row.left),
                "right": items_json(&row.right),
                "sep": row.sep,
            })
        })
        .collect();
    json!({
        "left": items_json(&spec.left),
        "right": items_json(&spec.right),
        "sep": spec.sep,
        "lines": items_json(&spec.lines),
        "rows": rows,
    })
}

fn agent_json(def: &AgentDef) -> serde_json::Value {
    json!({
        "description": def.description,
        "tools": def.tools,
        "model": def.model,
        "thinking": def.thinking.map(kage_core::ThinkingLevel::as_str),
        "max_turns": def.max_turns,
        "timeout": def.timeout.map(|timeout| timeout.as_secs()),
        "isolation": match def.isolation {
            Isolation::None => "none",
            Isolation::Worktree => "worktree",
        },
        "body": def.body,
    })
}

fn part<'a>(value: &'a stav::Value, name: &str) -> &'a stav::Value {
    value.get(name).unwrap_or_else(|| panic!("no field {name}"))
}

/// Compares what the compiler made of a component's default with the
/// native settings it was rendered from.
fn assert_settings(value: &stav::Value, settings: &Settings<'_>) {
    match settings {
        Settings::None => {
            let nothing = stav::Value::Struct {
                name: "NoSettings".to_owned(),
                fields: Vec::new(),
            };
            assert_eq!(value, &nothing);
        }
        Settings::Permissions(native) => assert_native(value, *native),
        Settings::Read(native) => assert_native(value, *native),
        Settings::Edit(native) => assert_native(value, *native),
        Settings::Grep(native) => assert_native(value, *native),
        Settings::Listing(native) => assert_native(value, *native),
        Settings::Shell { tool, process } => {
            assert_native(part(value, "tool"), *tool);
            assert_native(part(value, "process"), *process);
        }
        Settings::WebFetch(native) => assert_native(value, *native),
        Settings::WebSearch(native) => assert_native(value, *native),
        Settings::Media(native) => assert_native(value, *native),
        Settings::Speech(native) => assert_native(value, *native),
        Settings::Toggle(native) => assert_native(value, native),
        Settings::Delegation { toggle, limits } => {
            assert_native(part(value, "toggle"), toggle);
            assert_native(part(value, "limits"), *limits);
        }
        Settings::Command(spec) => assert_json(value, &command_json(spec)),
        Settings::Action(def) => assert_json(value, &json!({ "takes_integer": def.arg })),
        Settings::Slot(spec) => assert_json(value, &slot_json(spec)),
        Settings::Theme { dark, light } => {
            assert_json(value, &json!({ "dark": dark, "light": light }));
        }
        Settings::Provider(native) => assert_native(value, &native.cloned()),
        Settings::Acp(native) => assert_native(value, *native),
        Settings::Agent {
            definition,
            defaults,
        } => {
            assert_json(part(value, "definition"), &agent_json(definition));
            assert_native(part(value, "limits"), *defaults);
        }
    }
}

/// Every component keeps the settings of `config` through the compiler,
/// under its own id and nothing else.
fn assert_round_trip(config: &Config) {
    let prelude = reference(config, TYPES).unwrap().prelude();
    let evaluated = evaluate(&prelude, "").unwrap_or_else(|errors| panic!("{errors}"));
    let catalog = Catalog::builtin();
    let ids: Vec<String> = catalog
        .components()
        .iter()
        .map(|component| component.id.to_string())
        .collect();
    let stav::Value::Struct { fields, .. } = evaluated.value() else {
        panic!("the root is a struct");
    };
    assert!(fields.iter().map(|(key, _)| key).eq(&ids));
    for (component, id) in catalog.components().iter().zip(&ids) {
        assert_settings(setting(&evaluated, id), &component.settings(config));
    }
}

#[test]
fn every_default_survives_the_compiler() {
    assert_round_trip(&Config::default());
}

#[test]
fn configured_settings_survive_the_compiler() {
    assert_round_trip(&configured());
}

/// What a nested type lets its user leave out must mean what the host
/// makes of a key that is not there.
#[test]
fn omitted_nested_settings_take_the_host_defaults() {
    let source = r#"
provider_openai = ProviderOverride { models = [Model { id = "m" }] }
provider_groq = ProviderOverride {}
provider_acp = Acp { agents = { x = AcpAgent { command = "c" } } }
host_approval = Permissions { tools = { shell = ToolRules {} }, mcp = {}, extra_dirs = [] }
"#;
    let tables = r#"
providers.overrides.openai.models = [{ id = "m" }]
providers.overrides.groq = {}
acp.agents.x.command = "c"
permissions.tools.shell = {}
"#;
    let config = Config::parse(tables).unwrap();
    let evaluated =
        evaluate(&builtin_prelude(), source).unwrap_or_else(|errors| panic!("{errors}"));
    let ids = [
        "provider:openai",
        "provider:groq",
        "provider:acp",
        "host:approval",
    ];
    let catalog = Catalog::builtin();
    for id in ids {
        let component = catalog
            .components()
            .iter()
            .find(|component| component.id.to_string() == id)
            .unwrap_or_else(|| panic!("{id} has no entry"));
        assert_settings(setting(&evaluated, id), &component.settings(&config));
    }
}

#[test]
fn values_of_the_wrong_type_are_rejected() {
    let prelude = builtin_prelude();
    let valid = evaluate(&prelude, "tool_read.max_bytes = 5\n").unwrap();
    let read = setting(&valid, "tool:read");
    assert_eq!(part(read, "max_bytes"), &stav::Value::Int(5));

    for source in [
        "tool_read.max_bytes = \"many\"",
        "tool_read.max_bytes = 0",
        "tool_read.max_bytes = 1073741825",
        "tool_read.description = \" \"",
        "tool_read.timeout_ms = 1",
        "tool_read = NoSettings {}",
        "tool_shell.process.scrub_env = [1]",
        "tool_web_search.engine = google",
        "tool_generate_image.timeout_secs = 3601",
        "tool_agent.limits.thinking = none",
        "host_persistence.enabled = true",
        "host_approval.mcp = { srv = maybe }",
        "command_help.args = [\"topic\"]",
        "command_help.args = [flag()]",
        "action_Scroll.takes_integer = 1",
        "slot_header.left = [segment(name = \"clock\")]",
        "theme_default.dark = true",
        "provider_openai = ProviderOverride { models = [Model {}] }",
        "provider_openai = ProviderOverride { models = [Model { id = \"m\", efforts = [\"huge\"] }] }",
        "agent_explore.definition.isolation = \"container\"",
        "tool_missing = NoSettings {}",
    ] {
        assert!(evaluate(&prelude, source).is_err(), "{source}");
    }
}

#[test]
fn agent_limits_accept_exactly_what_their_options_accept() {
    let prelude = builtin_prelude();
    let page = Artifact::Page.render().unwrap();
    for name in [
        "agent_max_depth",
        "agent_max_running",
        "swarm_max_items",
        "swarm_timeout_ms",
        "agent_max_turns",
        "agent_timeout",
        "agent_budget",
    ] {
        let option = options::find(name).unwrap();
        let field = option.path.strip_prefix("agents.").unwrap();
        let OptionKind::Int { min, max, .. } = option.kind else {
            panic!("{name} is no whole number");
        };
        for value in [min - 1, min, max, max + 1] {
            let source = format!("tool_agent.limits.{field} = {value}");
            let accepted = option.validate(options::OptionValue::Int(value)).is_ok();
            assert_eq!(evaluate(&prelude, &source).is_ok(), accepted, "{source}");
        }
        assert!(
            page.contains(&format!("\n`Int where {min}..={max}`\n")),
            "{name}"
        );
    }
}

#[test]
fn the_agent_model_accepts_exactly_what_its_option_accepts() {
    let prelude = builtin_prelude();
    let option = options::find("agent_model").unwrap();
    for model in ["", " ", "\n", "inherit", "provider/model"] {
        let source = format!("tool_agent.limits.model = {}", quoted(model));
        let value = options::OptionValue::Str(model.to_owned());
        let accepted = option.validate(value).is_ok();
        assert_eq!(evaluate(&prelude, &source).is_ok(), accepted, "{source}");
    }
}

/// The built-in catalog with [`FIXTURE`] as one more action, and the
/// native items that go with it.
fn with_fixture(note: &'static str) -> (Catalog, Vec<String>) {
    let mut catalog = Catalog::builtin();
    let id = ComponentId::Action(&FIXTURE);
    catalog.components.push(Component::open(id, &[], note));
    let mut items = native_items();
    items.push(id.to_string());
    (catalog, items)
}

#[test]
fn an_added_component_changes_both_files() {
    let (catalog, items) = with_fixture(FIXTURE.doc);
    let config = Config::default();
    let extended = Reference::new(&catalog, &items, &config, TYPES).unwrap();

    let prelude = extended.prelude();
    assert_ne!(prelude, builtin_prelude());
    let evaluated = evaluate(&prelude, "").unwrap_or_else(|errors| panic!("{errors}"));
    let added = setting(&evaluated, "action:Fixture");
    assert_json(added, &json!({ "takes_integer": true }));

    let page = extended.page();
    assert_ne!(page, Artifact::Page.render().unwrap());
    assert!(page.contains("| `action:Fixture` | `Action` | Does nothing. |"));
}

#[test]
fn the_page_lists_every_component_and_type() {
    let page = Artifact::Page.render().unwrap();
    for component in Catalog::builtin().components() {
        assert!(
            page.contains(&format!("\n| `{}` | `", component.id)),
            "{}",
            component.id
        );
    }
    for decl in TYPES {
        assert!(
            page.contains(&format!("\n### `{}`\n", decl.name)),
            "{}",
            decl.name
        );
    }
    assert!(page.contains("\ntool:read = ReadTool { enabled = true, "));
}

#[test]
fn both_files_are_reproducible_ascii_with_their_command() {
    for (artifact, command) in [
        (Artifact::Prelude, "cargo xtask gen-component-prelude"),
        (Artifact::Page, "cargo xtask gen-component-docs"),
    ] {
        let text = artifact.render().unwrap();
        assert_eq!(text, artifact.render().unwrap());
        assert!(text.is_ascii());
        assert!(text.ends_with('\n') && !text.ends_with("\n\n"));
        assert!(
            text.lines()
                .next()
                .is_some_and(|line| line.contains(command))
        );
    }
}

#[test]
fn a_native_item_without_an_entry_is_refused() {
    let (_, items) = with_fixture(FIXTURE.doc);
    let refused = Reference::new(&Catalog::builtin(), &items, &Config::default(), TYPES);
    let missing = CatalogError::Missing("action:Fixture".to_owned());
    assert_eq!(refused.err(), Some(ReferenceError::Catalog(missing)));

    for id in [
        "host:recovery_shell",
        "command:help",
        "segment:model",
        "provider:openai",
    ] {
        let mut catalog = Catalog::builtin();
        catalog
            .components
            .retain(|component| component.id.to_string() != id);
        let refused = Reference::new(&catalog, &native_items(), &Config::default(), TYPES);
        let missing = CatalogError::Missing(id.to_owned());
        assert_eq!(refused.err(), Some(ReferenceError::Catalog(missing)));
    }
}

#[test]
fn a_component_listed_twice_is_refused() {
    let (mut catalog, items) = with_fixture(FIXTURE.doc);
    let id = ComponentId::Action(&FIXTURE);
    catalog
        .components
        .push(Component::open(id, &[], FIXTURE.doc));
    let refused = Reference::new(&catalog, &items, &Config::default(), TYPES);
    let duplicate = CatalogError::Duplicate(id);
    assert_eq!(refused.err(), Some(ReferenceError::Catalog(duplicate)));
}

#[test]
fn a_component_without_a_usable_description_is_refused() {
    for note in ["", "  ", "two\nlines", "caf\u{e9}"] {
        let (catalog, items) = with_fixture(note);
        let refused = Reference::new(&catalog, &items, &Config::default(), TYPES);
        let undocumented = ReferenceError::Undocumented("action:Fixture".to_owned());
        assert_eq!(refused.err(), Some(undocumented), "{note:?}");
    }
}

#[test]
fn components_that_would_share_a_field_are_refused() {
    static HYPHENATED: ActionDef = ActionDef {
        name: "Fix-ture",
        arg: false,
        doc: "Does nothing.",
    };
    static UNDERSCORED: ActionDef = ActionDef {
        name: "Fix_ture",
        arg: false,
        doc: "Does nothing.",
    };
    let mut catalog = Catalog::builtin();
    let mut items = native_items();
    for def in [&HYPHENATED, &UNDERSCORED] {
        catalog.components.push(Component::action(def));
        items.push(ComponentId::Action(def).to_string());
    }
    let refused = Reference::new(&catalog, &items, &Config::default(), TYPES);
    let shared = ReferenceError::FieldName {
        first: "action:Fix-ture".to_owned(),
        second: "action:Fix_ture".to_owned(),
        field: "action_Fix_ture".to_owned(),
    };
    assert_eq!(refused.err(), Some(shared));
}

/// [`TYPES`] with the declaration that has the name of `with` replaced.
fn redeclared(with: TypeDecl) -> Vec<TypeDecl> {
    let mut types = TYPES.to_vec();
    let replaced = types.iter_mut().find(|decl| decl.name == with.name);
    *replaced.expect("the type is declared") = with;
    types
}

const fn takes_integer(ty: &'static str, doc: &'static str) -> Field {
    Field {
        name: "takes_integer",
        ty,
        default: None,
        doc,
    }
}

const fn action(doc: &'static str, shape: Shape) -> TypeDecl {
    TypeDecl {
        name: "Action",
        doc,
        shape,
    }
}

const DOCUMENTED: &[Field] = &[takes_integer("Bool", "Fixture.")];

/// What the compiler says about the prelude that `types` would give.
#[track_caller]
fn compiler_refusal(types: &[TypeDecl]) -> String {
    match reference(&Config::default(), types) {
        Err(ReferenceError::Invalid(reason)) => reason,
        Err(other) => panic!("the compiler was not asked, because {other}"),
        Ok(_) => panic!("the declarations were accepted"),
    }
}

#[test]
fn fields_without_a_valid_type_are_refused() {
    const EMPTY: &[Field] = &[takes_integer("", "Fixture.")];
    const BLANK: &[Field] = &[takes_integer("   ", "Fixture.")];
    const NO_ARGUMENT: &[Field] = &[takes_integer("Option<>", "Fixture.")];
    const UNDECLARED: &[Field] = &[takes_integer("Option<Missing>", "Fixture.")];

    for fields in [EMPTY, BLANK, NO_ARGUMENT, UNDECLARED] {
        let types = redeclared(action("Fixture.", Shape::Struct(fields)));
        let reason = compiler_refusal(&types);
        assert!(reason.contains("components.stav:"), "{reason}");
    }
}

#[test]
fn repeated_names_are_refused() {
    const fn verdict(name: &'static str) -> Variant {
        Variant {
            name,
            payload: &[],
            doc: "Fixture.",
        }
    }
    const REPEATED: &[Variant] = &[
        verdict("allow"),
        verdict("ask"),
        verdict("deny"),
        verdict("allow"),
    ];

    let mut twice = TYPES.to_vec();
    twice.push(action("Fixture.", Shape::Struct(DOCUMENTED)));
    let mut root = TYPES.to_vec();
    root.push(TypeDecl {
        name: "Components",
        doc: "Fixture.",
        shape: Shape::Struct(&[]),
    });
    let variant = redeclared(TypeDecl {
        name: "PermissionAction",
        doc: "Fixture.",
        shape: Shape::Sum(REPEATED),
    });
    for (types, name) in [
        (twice, "`Action`"),
        (root, "`Components`"),
        (variant, "`allow`"),
    ] {
        let reason = compiler_refusal(&types);
        assert!(reason.contains(name), "{reason}");
    }
}

#[test]
fn incomplete_type_declarations_are_refused() {
    const UNDOCUMENTED: &[Field] = &[takes_integer("Bool", "")];
    const BLANK_VARIANT: &[Variant] = &[Variant {
        name: "fixture",
        payload: &[],
        doc: " ",
    }];

    let config = Config::default();
    let refused = |types: &[TypeDecl]| reference(&config, types).err();
    let undocumented = |name: &str| Some(ReferenceError::Undocumented(name.to_owned()));

    let complete = redeclared(action("Fixture.", Shape::Struct(DOCUMENTED)));
    assert_eq!(refused(&complete), None);

    let types = redeclared(action("", Shape::Struct(DOCUMENTED)));
    assert_eq!(refused(&types), undocumented("Action"));
    let types = redeclared(action("Fixture.", Shape::Struct(UNDOCUMENTED)));
    assert_eq!(refused(&types), undocumented("Action.takes_integer"));
    let types = redeclared(action("Fixture.", Shape::Sum(BLANK_VARIANT)));
    assert_eq!(refused(&types), undocumented("Action.fixture"));

    let mut types = TYPES.to_vec();
    types.retain(|decl| decl.name != "Action");
    let undeclared = ReferenceError::Undeclared("Action".to_owned());
    assert_eq!(refused(&types), Some(undeclared));

    let types = redeclared(action("Fixture.", Shape::Struct(&[])));
    let fields = ReferenceError::Fields("Action".to_owned());
    assert_eq!(refused(&types), Some(fields));

    for option in ["missing", "theme"] {
        let types = redeclared(action("Fixture.", Shape::Range(option)));
        let range = ReferenceError::Range(option.to_owned());
        assert_eq!(refused(&types), Some(range));
    }
}

#[test]
fn settings_without_a_typed_form_are_refused() {
    static DEEP: CommandSpec = CommandSpec {
        name: "outer",
        aliases: &[],
        description: "fixture",
        category: CommandCategory::Both,
        args: &[],
        subcommands: &[CommandSpec {
            name: "middle",
            aliases: &[],
            description: "fixture",
            category: CommandCategory::Both,
            args: &[],
            subcommands: &[CommandSpec {
                name: "inner",
                aliases: &[],
                description: "fixture",
                category: CommandCategory::Both,
                args: &[],
                subcommands: &[],
            }],
        }],
    };
    let nested = SlotSpec {
        rows: vec![SlotSpec {
            lines: vec![SlotItem::Text(ChromeSpan::default())],
            ..SlotSpec::default()
        }],
        ..SlotSpec::default()
    };
    assert!(settings::typed(&Settings::Command(&DEEP)).is_err());
    assert!(settings::typed(&Settings::Slot(nested.into())).is_err());

    let mut config = Config::default();
    config.tools.read.max_bytes = u64::MAX;
    let refused = reference(&config, TYPES).err();
    assert!(
        matches!(&refused, Some(ReferenceError::Settings { component, .. }) if component == "tool:read"),
        "{refused:?}"
    );
}

#[test]
fn only_the_exact_invocation_asks_for_a_file() {
    let requested = |args: &[&str]| Artifact::requested(args.iter().map(OsString::from));
    assert_eq!(requested(&[INVOCATION, "stav"]), Some(Artifact::Prelude));
    assert_eq!(requested(&[INVOCATION, "markdown"]), Some(Artifact::Page));
    for args in [
        &[][..],
        &[INVOCATION],
        &[INVOCATION, "html"],
        &[INVOCATION, "--help"],
        &[INVOCATION, "stav", "more"],
        &["stav", INVOCATION],
        &["--standalone", INVOCATION, "stav"],
        &["-p", INVOCATION],
        &["list"],
    ] {
        assert_eq!(requested(args), None, "{args:?}");
    }
    assert!(crate::Cli::try_parse_from(["kage", INVOCATION, "stav"]).is_err());
}
