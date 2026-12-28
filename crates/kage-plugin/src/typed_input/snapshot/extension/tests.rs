use std::fs;

use super::*;
use crate::registry::{ArgKind, ArgSpec, Availability, ClientScope, Fact, RhsDecl};
use api::{Profile, example};
use kage_core::keymap::Mode;
use stav::{Arg, CallOptions, Host, ImportRoot, MemoryLoader};

type Files = [(&'static str, String); 4];

const BOTH: &[Capability] = &[Capability::DraftInsert, Capability::SessionStatus];
const ALL: &[Capability] = &[
    Capability::DraftInsert,
    Capability::SessionStatus,
    Capability::ObserveKeys,
];
const HOOKS: &[Capability] = &[
    Capability::DraftInsert,
    Capability::SessionStatus,
    Capability::HookEvents,
    Capability::Context,
];

/// The example descriptor extended with registry declarations and the
/// `observe_keys` request, plus the matching entry observer and handler.
fn declared_example() -> Files {
    let mut files = example(false);
    files[0].1 = files[0].1.replace(
        "capabilities = [draft_insert, session_status]",
        "capabilities = [draft_insert, session_status, observe_keys]",
    );
    files[0].1 = files[0].1.replace(
        "api = 1",
        r#"api = 1
commands = {
  summarize = {
    description = "Summarize the review"
    aliases = ["s"]
    args = [{ name = "scope", kind = "choice", values = ["all", "mine"] }]
    when = ["run_idle"]
  }
}
keybindings = [
  { lhs = "<leader>s", mode = "n", client = "terminal", command = "summarize" },
  { lhs = "zz", action = "Scroll", count = 3 },
]
observers = { watch = { when = ["run_idle"] } }
"#,
    );
    files[1]
        .1
        .push_str("observer watch { run = review.watch }\n");
    files[2]
        .1
        .push_str("fn watch(key: Str) -> List<KeyEffect> = [consume]\n");
    files
}

fn write(root: &Path, files: &Files) {
    fs::create_dir_all(root.join("modules")).unwrap();
    for (path, source) in files {
        fs::write(root.join(path), source).unwrap();
    }
}

fn facts<'a>(root: &'a Path, grants: &'a [Capability]) -> Result<ConsentV1<'a>, InputError> {
    let input = Input {
        root,
        role: Role::Extension {
            approved_revision: None,
        },
        schema: api::EXTENSION,
    };
    let revision = Snapshot::capture(&input, 0, &mut Budget::default(), None)?.revision();
    Ok(ConsentV1 {
        root,
        owner: "local-review",
        revision,
        grants,
    })
}

fn verify(files: &Files, grants: &[Capability]) -> Result<Registration, InputError> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-review");
    write(&root, files);
    check(&facts(&root, grants)?, &["help", "local-review.exit"])
}

fn compiler(profile: Profile, files: &Files, entry: &str) -> Result<(), stav::Diagnostics> {
    let interface = profile.interface().unwrap();
    let mut loader = MemoryLoader::new();
    for (path, source) in files {
        loader = loader.with_file(Path::new("pkg").join(path), source);
    }
    let (host, mut spec) = Host::from_interface("api.stav", &interface, loader)?;
    spec.entries.push(Path::new("pkg").join(entry));
    spec.import_roots.push(ImportRoot::new("pkg"));
    stav::check(&host, &spec).map(|_| ())
}

#[test]
fn checked_example_resolves_both_handlers_and_returns_only_typed_data() {
    let files = example(false);
    compiler(Profile::DescriptorV1, &files, "kage.plugin.stav").unwrap();
    compiler(Profile::ExtensionV1, &files, "init.stav").unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-review");
    write(&root, &files);
    let (metadata, revision) = inspect(&root, "local-review").unwrap();
    assert_eq!(
        metadata.requests,
        BOTH.iter().copied().collect::<BTreeSet<_>>()
    );
    let consent = ConsentV1 {
        root: &root,
        owner: &metadata.owner,
        revision,
        grants: BOTH,
    };
    let (plan, program) = prepare(&consent, &[]).unwrap();
    assert_eq!(plan.revision, consent.revision);
    assert_eq!(plan.owner, "local-review");
    assert_eq!(plan.version, semver::Version::new(0, 1, 0));
    let command = &plan.commands["summarize"];
    let event = plan.on_finish.unwrap();
    assert_eq!(command, "review.summarize");
    assert_eq!(event, "review.finished");
    let mut options = CallOptions::default();
    options.limits = limits();
    let signature = Signature::new().param(Param::of::<String>());
    let run = program.function_dyn(command, &signature).unwrap();
    let draft = run
        .call(&options, vec![Arg::Value(Value::Str("changes".into()))])
        .unwrap();
    assert_eq!(
        draft.to_canonical_json().unwrap(),
        r#"[{"insert":{"text":"Summarize changes"}}]"#
    );
    assert!(run.call(&options, vec![Arg::Value(Value::Int(1))]).is_err());
    assert!(program.function_dyn(&event, &signature).is_err());
    assert!(program.function_dyn("review.missing", &signature).is_err());
    let signature = Signature::new().param(Param::of::<i64>());
    let finished = program.function_dyn(&event, &signature).unwrap();
    let badge = finished
        .call(&options, vec![Arg::Value(Value::Int(2))])
        .unwrap();
    assert_eq!(
        badge.to_canonical_json().unwrap(),
        r#"[{"badge":{"text":"Finished 2 runs"}}]"#
    );
}

#[test]
fn parsed_examples_with_wrong_signatures_fail_the_interface_and_the_host_check() {
    let mut arity = example(false);
    arity[2].1 = arity[2].1.replace("scope: Str", "scope: Str, extra: Int");
    let mut finish_arity = example(false);
    finish_arity[2].1 = finish_arity[2]
        .1
        .replace("count: Int", "count: Int, extra: Int");
    let mut missing = example(false);
    missing[1]
        .1
        .push_str("command second { run = review.missing }\n");
    let mut variant = example(false);
    variant[2].1 = variant[2].1.replace("insert(", "badge(");
    for files in [example(true), arity, finish_arity, missing, variant] {
        for (_, source) in &files {
            assert!(stav::parse(source).diagnostics.is_empty());
        }
        assert!(compiler(Profile::ExtensionV1, &files, "init.stav").is_err());
        assert_eq!(verify(&files, BOTH).err().unwrap().code, "check");
    }
}

#[test]
fn descriptor_is_required_typed_data_and_cannot_select_an_entry_or_unknown_api() {
    for (old, new, code) in [
        (
            "descriptor_version = 1",
            "descriptor_version = 2",
            "descriptor-version",
        ),
        ("api = 1", "api = 0", "extension-api"),
        ("0.1.0", "latest", "package-version"),
        ("local-review", "other", "extension-owner"),
        ("draft_insert", "raw_process", "check"),
        ("draft_insert", "session_status", "duplicate-capability"),
        ("api = 1", "api = 1\nentry = \"other.stav\"", "check"),
        (
            "descriptor_version = 1",
            "import \"./modules/review.stav\" as r\ndescriptor_version = 1",
            "imports-denied",
        ),
    ] {
        let mut files = example(false);
        for index in [0, 3] {
            files[index].1 = files[index].1.replace(old, new);
        }
        assert_eq!(verify(&files, BOTH).err().unwrap().code, code, "{new}");
    }
    for index in [0, 1, 3] {
        let mut files = example(false);
        files[index].0 = "plugin.stav";
        let error = verify(&files, BOTH).err().unwrap();
        assert_eq!(error.code, "source-missing");
    }
}

#[test]
fn a_manifest_change_alone_invalidates_the_approval() {
    let files = example(false);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-review");
    write(&root, &files);
    let (before, revision) = inspect(&root, "local-review").unwrap();
    let mut consent = ConsentV1 {
        root: &root,
        owner: "local-review",
        revision,
        grants: BOTH,
    };
    assert!(check(&consent, &[]).is_ok());
    let manifest = files[3].1.replace("0.1.0", "0.1.1");
    fs::write(root.join("stav.pkg.stav"), manifest).unwrap();
    assert_eq!(
        check(&consent, &[]).err().unwrap().code,
        "extension-not-approved"
    );
    let (after, revision) = inspect(&root, "local-review").unwrap();
    assert_ne!(consent.revision, revision);
    assert_eq!(before.requests, after.requests);
    consent.revision = revision;
    let version = check(&consent, &[]).unwrap().version;
    assert_eq!(version, semver::Version::new(0, 1, 1));
}

#[test]
fn a_package_with_a_dependency_or_an_invalid_name_is_never_inspected_or_checked() {
    for (old, new, reason) in [
        (
            "version",
            "deps = { helper = { path = \"../helper\" } }\nversion",
            "manifest-dependencies",
        ),
        ("local-review", "Local-Review", "[a-z][a-z0-9-]{0,63}"),
    ] {
        let mut files = example(false);
        files[3].1 = files[3].1.replace(old, new);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("local-review");
        write(&root, &files);
        let inspected = inspect(&root, "local-review").err().unwrap();
        let checked = check(&facts(&root, BOTH).unwrap(), &[]).err().unwrap();
        for error in [inspected, checked] {
            assert_eq!(error.code, "check");
            assert!(error.to_string().contains(reason), "{error}");
        }
    }
}

#[test]
fn compiler_acceptance_never_supplies_owner_consent_or_reusable_grants() {
    let files = example(false);
    compiler(Profile::ExtensionV1, &files, "init.stav").unwrap();
    assert_eq!(verify(&files, &[]).err().unwrap().code, "extension-grants");
    for (omit, granted) in [
        ("draft_insert, ", Capability::SessionStatus),
        (", session_status", Capability::DraftInsert),
    ] {
        let mut one = files.clone();
        one[0].1 = one[0].1.replace(omit, "");
        assert_eq!(
            verify(&one, &[granted]).err().unwrap().code,
            "undeclared-handler"
        );
        one[1].1 = one[1]
            .1
            .lines()
            .filter(|line| match granted {
                Capability::SessionStatus => !line.starts_with("command"),
                Capability::DraftInsert => !line.starts_with("on_finish"),
                Capability::ObserveKeys => !line.starts_with("observer"),
                Capability::HookEvents => !line.starts_with("hook"),
                // Context and session_write are consent only and name
                // no entry block.
                Capability::Context | Capability::SessionWrite => true,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let plan = verify(&one, &[granted]).unwrap();
        assert_eq!(
            plan.on_finish.is_some(),
            granted == Capability::SessionStatus
        );
        assert_eq!(
            plan.commands.is_empty(),
            granted == Capability::SessionStatus
        );
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-review");
    write(&root, &files);
    let mut consent = facts(&root, BOTH).unwrap();
    consent.owner = "other";
    assert_eq!(check(&consent, &[]).err().unwrap().code, "extension-owner");
    consent.owner = "local-review";
    for (path, text) in &files {
        fs::write(root.join(path), format!("{text}# changed\n")).unwrap();
        assert_eq!(
            check(&consent, &[]).err().unwrap().code,
            "extension-not-approved"
        );
        fs::write(root.join(path), text).unwrap();
    }
}

#[test]
fn reserved_names_ambiguous_modules_and_duplicate_commands_never_register() {
    for (addition, code) in [
        (
            "command help { run = review.summarize }",
            "reserved-command",
        ),
        (
            "command exit { run = review.summarize }",
            "reserved-command",
        ),
        ("command summarize { run = review.summarize }", "check"),
        ("commands = {}", "extension-entry"),
        (
            "import \"./modules/review.stav\" as review",
            "duplicate-import-alias",
        ),
        (
            "import \"./modules/./review.stav\" as other",
            "duplicate-module-alias",
        ),
    ] {
        let mut files = example(false);
        if addition.starts_with("import") {
            files[1].1 = format!("{addition}\n{}", files[1].1);
        } else {
            files[1].1.push_str(addition);
        }
        assert_eq!(
            verify(&files, BOTH).err().map(|e| e.code),
            Some(code),
            "{addition}"
        );
    }
}

#[test]
fn settings_cannot_register_handlers_and_extensions_cannot_access_host_services() {
    let mut files = example(false);
    for profile in [Profile::UserV1, Profile::ManagedV1, Profile::ProjectV1] {
        assert!(compiler(profile, &files, "init.stav").is_err());
    }
    for source in [
        "ui = { mouse = true }\n",
        "permissions = { extra_dirs = [] }\n",
        "shell = { program = \"fake\" }\n",
    ] {
        files[1].1 = source.to_owned();
        assert!(compiler(Profile::ExtensionV1, &files, "init.stav").is_err());
        assert_eq!(verify(&files, BOTH).err().unwrap().code, "extension-entry");
    }
    let mut files = example(false);
    files[2].1.push_str("fn leak() -> Str = env(\"PRIVATE\")\n");
    let error = verify(&files, BOTH).err().unwrap();
    assert_eq!(error.code, "check");
    assert!(!error.to_string().contains("PRIVATE"));
}

#[test]
fn settings_can_only_bind_admitted_command_ids_in_their_own_role() {
    use crate::typed_input::{check_inputs, settings};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join(".kage")).unwrap();
    let binding = r#"keybindings = { bindings = { "r" = "local-review.summarize" } }"#;
    for path in ["kage.config.stav", ".kage/kage.config.stav"] {
        fs::write(root.join(path), binding).unwrap();
    }
    let ids = CommandIds {
        user: &["local-review.summarize"],
        project: &["native.scroll"],
    };
    let input = |role, schema| Input { root, role, schema };
    check_inputs(&[input(Role::User, settings::USER)], ids).unwrap();
    let project = check_inputs(&[input(Role::Project, settings::PROJECT)], ids);
    assert_eq!(project.err().unwrap().code, "command-not-approved");
    let managed = format!("schema = 1\n{binding}");
    fs::write(root.join("kage.managed.stav"), managed).unwrap();
    let managed = check_inputs(&[input(Role::Managed, settings::MANAGED)], ids);
    assert_eq!(managed.err().unwrap().code, "check");
}

#[test]
fn compiler_does_not_negotiate_api_versions() {
    let mut files = example(false);
    files[0].1 = files[0].1.replace("api = 1", "api = 2");
    compiler(Profile::DescriptorV1, &files, "kage.plugin.stav").unwrap();
    assert_eq!(verify(&files, BOTH).err().unwrap().code, "extension-api");
}

#[test]
fn a_reserved_package_namespace_cannot_supply_qualified_ids() {
    let tmp = tempfile::tempdir().unwrap();
    for (owner, code) in [
        ("native", "extension-owner"),
        ("kage", "extension-owner"),
        ("builtin", "extension-owner"),
        ("Kage", "check"),
        ("other.path", "check"),
    ] {
        let mut files = example(false);
        files[3].1 = files[3].1.replace("local-review", owner);
        let root = tmp.path().join(owner);
        write(&root, &files);
        let mut consent = facts(&root, BOTH).unwrap();
        consent.owner = owner;
        assert_eq!(check(&consent, &[]).err().unwrap().code, code);
    }
}

#[test]
fn missing_capabilities_pass_static_check_but_fail_before_entry_registration() {
    let mut files = example(false);
    files[0].1 = files[0]
        .1
        .replace("capabilities = [draft_insert, session_status]", "");
    compiler(Profile::DescriptorV1, &files, "kage.plugin.stav").unwrap();
    files[1].1.push_str("command help { run = review.missing }");
    let error = verify(&files, &[]).err().unwrap();
    assert_eq!(error.code, "eval");
    assert_eq!(error.locations[0].0, "E0801");
    assert!(error.to_string().contains("Static checking passed"));
    assert!(error.to_string().contains("capabilities"));
}

#[test]
fn checked_command_and_finish_registrations_reject_narrow_inputs() {
    for (alias, declared, narrow, kind) in [
        (
            "",
            "count: Int",
            "count: Int where 0..=1",
            "review.finished",
        ),
        (
            "type Tiny = Int where 0..=1\ntype Count = Tiny\n",
            "count: Int",
            "count: Count",
            "review.finished",
        ),
        (
            "",
            "scope: Str",
            "scope: Str where nonEmpty",
            "review.summarize",
        ),
        (
            "type Narrow = Str where nonEmpty\ntype Text = Narrow\n",
            "scope: Str",
            "scope: Text",
            "review.summarize",
        ),
    ] {
        let mut files = example(false);
        files[2].1 = format!("{alias}{}", files[2].1.replace(declared, narrow));
        assert!(stav::parse(&files[2].1).diagnostics.is_empty());
        compiler(Profile::ExtensionV1, &files, "init.stav").unwrap();
        let error = verify(&files, BOTH).err().unwrap();
        assert_eq!(error.code, "handler-input-domain");
        assert_eq!(
            error.locations,
            [("handler-input-domain", 3, files[1].1.find(kind).unwrap())]
        );
        assert!(error.to_string().contains("unrefined"));
    }
}

#[test]
fn callbacks_resolve_the_selected_module_and_allow_full_domain_aliases_and_pure_helpers() {
    let files = example(false);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-review");
    write(&root, &files);
    let descriptor = root.join("init.stav");
    let source = format!(
        "import \"./modules/unused.stav\" as ignored\n{}",
        files[1].1
    );
    fs::write(descriptor, source).unwrap();
    fs::write(
        root.join("modules/unused.stav"),
        "fn finished(n: Int where 0..=1) -> List<StatusEffect> = [badge(\"unused\")]\n",
    )
    .unwrap();
    fs::write(
        root.join("modules/domain.stav"),
        "type Count = Int\ntype Arg = Str\n",
    )
    .unwrap();
    let module = files[2]
        .1
        .replace("count: Int", "count: domain.Count")
        .replace("scope: Str", "scope: Text")
        .replace("Finished #{count} runs", "Finished #{add_one(count)} runs");
    fs::write(
        root.join("modules/review.stav"),
        format!(
            "import \"./domain.stav\" as domain\ntype Text = domain.Arg\n\
             fn helper(n: Int where 0..=1) -> Int = n\n\
             fn add_one(n: Int) -> Int = n + helper(1)\n{module}"
        ),
    )
    .unwrap();
    let (registration, program) = prepare(&facts(&root, BOTH).unwrap(), &[]).unwrap();
    let signature = Signature::new().param(Param::of::<i64>());
    let finished = program
        .function_dyn(registration.on_finish.as_deref().unwrap(), &signature)
        .unwrap();
    let mut options = CallOptions::default();
    options.limits = limits();
    let result = finished
        .call(&options, vec![Arg::Value(Value::Int(2))])
        .unwrap();
    assert_eq!(
        result.to_canonical_json().unwrap(),
        r#"[{"badge":{"text":"Finished 3 runs"}}]"#
    );
    let signature = Signature::new().param(Param::of::<String>());
    let command = program
        .function_dyn(&registration.commands["summarize"], &signature)
        .unwrap();
    let result = command
        .call(&options, vec![Arg::Value(Value::Str(String::new()))])
        .unwrap();
    assert_eq!(
        result.to_canonical_json().unwrap(),
        r#"[{"insert":{"text":"Summarize "}}]"#
    );
}

#[test]
fn a_binding_that_only_holds_a_function_address_is_not_a_direct_handler() {
    let mut files = example(false);
    files[1].1 = files[1].1.replace("review.finished", "review.selected");
    files[2]
        .1
        .push_str("let selected: FnName<Fn(Int) -> List<StatusEffect>> = finished\n");
    compiler(Profile::ExtensionV1, &files, "init.stav").unwrap();
    let error = verify(&files, BOTH).err().unwrap();
    assert_eq!(error.code, "handler-direct");
    assert!(
        error
            .to_string()
            .contains("not a value holding its address")
    );
}

#[test]
fn a_refinement_in_an_imported_alias_cannot_narrow_the_finish_input() {
    let files = example(false);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-review");
    write(&root, &files);
    fs::write(
        root.join("modules/domain.stav"),
        "type Count = Int where 0..=1\n",
    )
    .unwrap();
    let module = files[2].1.replace("count: Int", "count: domain.Count");
    fs::write(
        root.join("modules/review.stav"),
        format!("import \"./domain.stav\" as domain\n{module}"),
    )
    .unwrap();
    let error = check(&facts(&root, BOTH).unwrap(), &[]).err().unwrap();
    assert_eq!(error.code, "handler-input-domain");
}

#[test]
fn a_version_one_handler_does_not_use_a_generic_alias_at_the_boundary() {
    let mut files = example(false);
    let module = files[2].1.replace("count: Int", "count: Identity<Int>");
    files[2].1 = format!("type Identity<T> = T\n{module}");
    compiler(Profile::ExtensionV1, &files, "init.stav").unwrap();
    let error = verify(&files, BOTH).err().unwrap();
    assert_eq!(error.code, "handler-input-domain");
}

#[test]
fn inspection_cannot_approve_or_compile_the_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-review");
    let mut files = example(false);
    files[1].1 = files[1].1.replace("review.summarize", "review.missing");
    write(&root, &files);
    let (descriptor, revision) = inspect(&root, "local-review").unwrap();
    let mut consent = ConsentV1 {
        root: &root,
        owner: &descriptor.owner,
        revision,
        grants: &[],
    };
    assert_eq!(
        check(&consent, &[]).err().unwrap().code(),
        "extension-grants"
    );
    consent.grants = BOTH;
    assert_eq!(check(&consent, &[]).err().unwrap().code(), "check");
    write(&root, &example(false));
    assert_eq!(
        check(&consent, &[]).err().unwrap().code(),
        "extension-not-approved"
    );
    consent.revision = inspect(&root, "local-review").unwrap().1;
    assert!(check(&consent, &[]).is_ok());
}

#[test]
fn descriptor_declarations_join_entry_handlers_into_a_checked_package() {
    let plan = verify(&declared_example(), ALL).unwrap();
    let commands = &plan.declarations.commands;
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "summarize");
    assert_eq!(commands[0].description, "Summarize the review");
    assert_eq!(commands[0].aliases, ["s"]);
    assert_eq!(
        commands[0].args,
        [ArgSpec {
            name: "scope".into(),
            kind: ArgKind::Choice,
            values: vec!["all".into(), "mine".into()],
            optional: false,
        }]
    );
    assert_eq!(commands[0].availability, Availability::new([Fact::RunIdle]));
    let bindings = &plan.declarations.bindings;
    assert_eq!(bindings.len(), 2);
    assert_eq!(bindings[0].lhs, "<leader>s");
    assert_eq!(bindings[0].mode, Mode::Normal);
    assert_eq!(bindings[0].client, ClientScope::Terminal);
    assert_eq!(bindings[0].rhs, RhsDecl::Command("summarize".into()));
    assert_eq!(bindings[0].availability, Availability::always());
    assert_eq!(
        bindings[1].rhs,
        RhsDecl::Action {
            name: "Scroll".into(),
            count: Some(3),
        }
    );
    let observers = &plan.declarations.observers;
    assert_eq!(observers.len(), 1);
    assert_eq!(observers[0].name, "watch");
    assert_eq!(observers[0].handler.as_deref(), Some("review.watch"));
    assert_eq!(observers[0].condition, Availability::new([Fact::RunIdle]));
    assert!(!observers[0].remove);
}

#[test]
fn a_descriptor_command_without_an_entry_handler_is_refused() {
    let mut files = example(false);
    files[0].1 = files[0].1.replace(
        "api = 1",
        "api = 1\ncommands = { ghost = { description = \"missing\" } }\n",
    );
    assert_eq!(
        verify(&files, BOTH).err().unwrap().code,
        "declaration-command"
    );
}

#[test]
fn an_observer_declaration_without_an_entry_handler_is_refused() {
    let mut files = declared_example();
    files[0].1 = files[0].1.replace(
        "observers = { watch = { when = [\"run_idle\"] } }",
        "observers = { watch = { when = [\"run_idle\"] }, ghost = { } }",
    );
    assert_eq!(
        verify(&files, ALL).err().unwrap().code,
        "declaration-observer"
    );
}

#[test]
fn registry_check_failures_surface_as_declaration_check() {
    for (item, reason) in [
        (
            "  { lhs = \"<leader>s\", mode = \"n\", client = \"terminal\", command = \"summarize\" },\n",
            "duplicate key",
        ),
        (
            "  { lhs = \"<leader>x\", remove = true },\n",
            "removal of an absent binding",
        ),
        (
            "  { lhs = \"zz\", action = \"Cancel\", count = 2 },\n",
            "count on an action without one",
        ),
        ("  { lhs = \"zz\", action = \"Nope\" },\n", "unknown action"),
    ] {
        let mut files = declared_example();
        files[0].1 = files[0]
            .1
            .replace("keybindings = [\n", &format!("keybindings = [\n{item}"));
        let error = verify(&files, ALL).err().unwrap();
        assert_eq!(error.code, "declaration-check", "{reason}: {error}");
    }
}

#[test]
fn removing_a_built_in_default_key_passes_the_prepare_check() {
    let mut files = declared_example();
    files[0].1 = files[0].1.replace(
        "keybindings = [\n",
        "keybindings = [\n  { lhs = \"?\", mode = \"n\", remove = true },\n",
    );
    let plan = verify(&files, ALL).unwrap();
    let removal = plan
        .declarations
        .bindings
        .iter()
        .find(|binding| binding.rhs == RhsDecl::Remove)
        .unwrap();
    assert_eq!(removal.lhs, "?");
}

#[test]
fn an_observer_name_outside_the_name_rules_is_reserved_observer() {
    let files = declared_example();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-review");
    write(&root, &files);
    let (mut plan, program) = prepare(&facts(&root, ALL).unwrap(), &[]).unwrap();
    let value = stav::Value::Map(vec![
        ("commands".to_owned(), stav::Value::Map(Vec::new())),
        (
            "observers".to_owned(),
            stav::Value::Map(vec![(
                "bad name".to_owned(),
                stav::Value::Map(vec![(
                    "run".to_owned(),
                    stav::Value::Str("review.watch".to_owned()),
                )]),
            )]),
        ),
    ]);
    assert_eq!(
        plan.handlers(&value, &program, &[]).unwrap_err().code(),
        "reserved-observer"
    );
}

#[test]
fn an_observer_handler_requires_the_capability_and_the_exact_signature() {
    let observer = "observer watch { run = review.watch }\n";
    let watch = "fn watch(key: Str) -> List<KeyEffect> = [consume]\n";
    let mut files = example(false);
    files[1].1.push_str(observer);
    files[2].1.push_str(watch);
    assert_eq!(
        verify(&files, BOTH).err().unwrap().code,
        "undeclared-handler"
    );
    for (module, code, reason) in [
        (
            watch.replace("key: Str", "key: Int"),
            "check",
            "the key parameter must be Str",
        ),
        (
            watch.replace("List<KeyEffect>", "List<CommandEffect>"),
            "check",
            "the return must be List<KeyEffect>",
        ),
        (
            watch.replace("key: Str", "key: Str where nonEmpty"),
            "handler-input-domain",
            "the key input must be unrefined",
        ),
    ] {
        let mut files = declared_example();
        let suffix = files[2].1.len();
        files[2].1.truncate(suffix - watch.len());
        files[2].1.push_str(&module);
        assert_eq!(verify(&files, ALL).err().unwrap().code, code, "{reason}");
    }
}

#[test]
fn unknown_fact_names_and_argument_kinds_are_refused_not_dropped() {
    for (addition, code) in [
        (
            "commands = { summarize = { when = [\"run_idel\"] } }",
            "declaration-fact",
        ),
        (
            "commands = { summarize = { args = [{ name = \"scope\", kind = \"number\" }] } }",
            "declaration-list",
        ),
        (
            "observers = { \"other.watch\" = { remove = true, when = [\"nope\"] } }",
            "declaration-fact",
        ),
    ] {
        let mut files = example(false);
        files[0].1.push_str(addition);
        let error = verify(&files, BOTH).err().unwrap();
        assert_eq!(error.code, code, "{addition}");
    }
    let mut files = declared_example();
    files[0].1 = files[0].1.replace(
        "observers = { watch = { when = [\"run_idle\"] } }",
        "observers = { watch = { when = [\"nope\"] } }",
    );
    assert_eq!(verify(&files, ALL).err().unwrap().code, "declaration-fact");
}

#[test]
fn malformed_binding_fields_carry_their_own_codes() {
    for (item, code) in [
        (
            "  { lhs = \"q\", mode = \"x\", command = \"summarize\" },",
            "declaration-mode",
        ),
        (
            "  { lhs = \"q\", client = \"either\", command = \"summarize\" },",
            "declaration-client",
        ),
        (
            "  { lhs = \"q\", command = \"summarize\", nop = true },",
            "declaration-rhs",
        ),
        ("  { lhs = \"q\" },", "declaration-rhs"),
        (
            "  { lhs = \"q\", command = \"summarize\", when = [\"bogus\"] },",
            "declaration-fact",
        ),
    ] {
        let mut files = example(false);
        files[0]
            .1
            .push_str(format!("keybindings = [\n{item}\n]\n").as_str());
        let error = verify(&files, BOTH).err().unwrap();
        assert_eq!(error.code, code, "{item}");
    }
}

/// The example descriptor extended with the `hook_events` capability,
/// one group and three declared hooks over the three catalog modes,
/// plus the entry blocks and the module handlers they join with.
fn hooked_example() -> Files {
    let mut files = example(false);
    files[0].1 = files[0].1.replace(
        "capabilities = [draft_insert, session_status]",
        "capabilities = [draft_insert, session_status, hook_events, context]",
    );
    files[0].1 = files[0].1.replace(
        "api = 1",
        r#"api = 1
hook_groups = { polish = { clear = false } }
hooks = {
  grow = { event = "before_provider_request", priority = 3, group = "polish" },
  spy = { event = "tool_call", pattern = "grep", once = true },
  gate = { event = "session_before_switch" },
}
"#,
    );
    files[1].1.push_str(
        "transform grow { run = review.grow }\n\
         hook spy { run = review.spy }\n\
         guard gate { run = review.gate }\n",
    );
    files[2].1.push_str(
        "fn grow(text: Str) -> Str = \"#{text}!\"\n\
         fn spy(text: Str) -> List<ObserveEffect> = [note(text)]\n\
         fn gate(text: Str) -> Option<GuardEffect> = deny(\"no\")\n",
    );
    files
}

#[test]
fn descriptor_hook_declarations_join_entry_handlers_into_a_checked_package() {
    let plan = verify(&hooked_example(), HOOKS).unwrap();
    assert_eq!(
        plan.capabilities,
        HOOKS.iter().copied().collect::<BTreeSet<_>>()
    );
    let hooks = &plan.hooks.hooks;
    assert_eq!(hooks.len(), 3);
    let by_name = |name: &str| hooks.iter().find(|decl| decl.name == name).unwrap();
    let grow = by_name("grow");
    assert_eq!(grow.event, "before_provider_request");
    assert_eq!(grow.handler.as_deref(), Some("review.grow"));
    assert_eq!(grow.priority, 3);
    assert_eq!(grow.pattern, "*");
    assert_eq!(grow.group, "polish");
    assert!(!grow.once);
    assert!(!grow.remove);
    let spy = by_name("spy");
    assert_eq!(spy.event, "tool_call");
    assert_eq!(spy.handler.as_deref(), Some("review.spy"));
    assert_eq!(spy.priority, 0);
    assert_eq!(spy.pattern, "grep");
    assert!(spy.once);
    assert!(spy.group.is_empty());
    let gate = by_name("gate");
    assert_eq!(gate.event, "session_before_switch");
    assert_eq!(gate.handler.as_deref(), Some("review.gate"));
    assert_eq!(gate.pattern, "*");
    assert_eq!(
        plan.hooks.groups,
        [crate::hooks::HookGroupDecl {
            name: "polish".into(),
            clear: false,
        }]
    );
    let addresses = &plan.hook_handlers;
    assert_eq!(
        addresses[&crate::hooks::HookMode::Transform]["grow"],
        "review.grow"
    );
    assert_eq!(
        addresses[&crate::hooks::HookMode::Observe]["spy"],
        "review.spy"
    );
    assert_eq!(
        addresses[&crate::hooks::HookMode::Guard]["gate"],
        "review.gate"
    );
}

#[test]
fn a_resources_discover_hook_transforms_through_its_block_map() {
    let mut files = hooked_example();
    files[0].1 = files[0].1.replace(
        "spy = { event = \"tool_call\", pattern = \"grep\", once = true },",
        "spy = { event = \"resources_discover\" },",
    );
    files[1].1 = files[1].1.replace("hook spy", "transform spy");
    files[2].1 = files[2].1.replace(
        "fn spy(text: Str) -> List<ObserveEffect> = [note(text)]",
        "fn spy(text: Str) -> Str = text",
    );
    let plan = verify(&files, HOOKS).unwrap();
    let spy = plan
        .hooks
        .hooks
        .iter()
        .find(|decl| decl.name == "spy")
        .unwrap();
    assert_eq!(spy.event, "resources_discover");
    assert_eq!(spy.handler.as_deref(), Some("review.spy"));
    assert_eq!(
        plan.hook_handlers[&crate::hooks::HookMode::Transform]["spy"],
        "review.spy"
    );
}

#[test]
fn a_hook_address_outside_its_events_mode_is_refused() {
    let mut files = hooked_example();
    files[1].1 = files[1].1.replace("transform grow", "hook grow");
    files[2].1 = files[2].1.replace(
        "fn grow(text: Str) -> Str = \"#{text}!\"",
        "fn grow(text: Str) -> List<ObserveEffect> = [note(text)]",
    );
    assert_eq!(
        verify(&files, HOOKS).err().unwrap().code,
        "declaration-hook"
    );
}

#[test]
fn an_unknown_hook_event_is_refused() {
    let mut files = hooked_example();
    files[0].1 = files[0].1.replace(
        "event = \"session_before_switch\"",
        "event = \"turn_begun\"",
    );
    assert_eq!(
        verify(&files, HOOKS).err().unwrap().code,
        "declaration-hook"
    );
}

#[test]
fn a_hook_handler_requires_the_hook_events_capability() {
    let mut files = hooked_example();
    files[0].1 = files[0].1.replace(
        "capabilities = [draft_insert, session_status, hook_events, context]",
        "capabilities = [draft_insert, session_status]",
    );
    assert_eq!(
        verify(&files, BOTH).err().unwrap().code,
        "undeclared-handler"
    );
}

#[test]
fn a_context_bearing_hook_requires_the_context_capability() {
    const WITHOUT_CONTEXT: &[Capability] = &[
        Capability::DraftInsert,
        Capability::SessionStatus,
        Capability::HookEvents,
    ];
    let mut files = hooked_example();
    files[0].1 = files[0].1.replace(
        "capabilities = [draft_insert, session_status, hook_events, context]",
        "capabilities = [draft_insert, session_status, hook_events]",
    );
    let error = verify(&files, WITHOUT_CONTEXT).err().unwrap();
    assert_eq!(error.code(), "declaration-hook-capability");
    assert!(error.to_string().contains("context"), "{error}");
    verify(&hooked_example(), HOOKS).unwrap();
}

#[test]
fn a_hook_removal_declaration_passes_the_prepare_check() {
    let mut files = hooked_example();
    files[0].1 = files[0].1.replace(
        "  gate = { event = \"session_before_switch\" },",
        "  gate = { remove = true },\n  \"other.watch\" = { remove = true },",
    );
    let plan = verify(&files, HOOKS).unwrap();
    let removals: Vec<_> = plan
        .hooks
        .hooks
        .iter()
        .filter(|decl| decl.remove)
        .map(|decl| decl.name.as_str())
        .collect();
    assert_eq!(removals, ["gate", "other.watch"]);
    assert_eq!(
        plan.hook_handlers[&crate::hooks::HookMode::Guard]["gate"],
        "review.gate"
    );
}

#[test]
fn a_declared_transform_hook_runs_on_the_prepared_program() {
    let files = hooked_example();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-review");
    write(&root, &files);
    let (registration, program) = prepare(&facts(&root, HOOKS).unwrap(), &[]).unwrap();
    let address = registration
        .hooks
        .hooks
        .iter()
        .find(|decl| decl.name == "grow")
        .unwrap()
        .handler
        .clone()
        .unwrap();
    let mut options = CallOptions::default();
    options.limits = limits();
    let signature = Signature::new().param(Param::of::<String>());
    let run = program.function_dyn(&address, &signature).unwrap();
    let result = run
        .call(&options, vec![Arg::Value(Value::Str("base".into()))])
        .unwrap();
    assert_eq!(result.to_canonical_json().unwrap(), "\"base!\"");
}

#[test]
fn declared_settings_join_into_the_registration_with_their_kinds() {
    let mut files = example(false);
    files[0].1 = files[0].1.replace(
        "api = 1",
        r#"api = 1
settings = {
  verbose = { kind = "bool" }
  depth = { kind = "int" }
  weight = { kind = "float" }
  label = { kind = "string" }
  flavor = { kind = "choice", values = ["mint", "plain"] }
}
"#,
    );
    let registration = verify(&files, BOTH).unwrap();
    let verbose = registration.settings.get("verbose").unwrap();
    assert_eq!(verbose.kind, SettingKind::Bool);
    assert!(verbose.accepts(&Value::Bool(true)));
    assert!(!verbose.accepts(&Value::Int(1)));
    assert_eq!(verbose.expected(), "a boolean");
    let depth = registration.settings.get("depth").unwrap();
    assert!(depth.accepts(&Value::Int(3)));
    assert!(!depth.accepts(&Value::Float(3.0)));
    assert_eq!(depth.expected(), "an integer");
    let weight = registration.settings.get("weight").unwrap();
    assert!(weight.accepts(&Value::Float(0.5)));
    assert!(weight.accepts(&Value::Int(1)));
    assert_eq!(weight.expected(), "a number");
    let label = registration.settings.get("label").unwrap();
    assert!(label.accepts(&Value::Str("ok".into())));
    assert!(!label.accepts(&Value::Bool(false)));
    let flavor = registration.settings.get("flavor").unwrap();
    assert!(flavor.accepts(&Value::Str("mint".into())));
    assert!(!flavor.accepts(&Value::Str("vanilla".into())));
    assert_eq!(flavor.expected(), "one of \"mint\", \"plain\"");
}

#[test]
fn unknown_setting_kinds_and_empty_choices_are_refused() {
    for (_old, new, code) in [
        (
            "settings = { depth = { kind = \"int\" } }",
            "settings = { depth = { kind = \"numeric\" } }",
            "descriptor-setting-kind",
        ),
        (
            "settings = { flavor = { kind = \"choice\" } }",
            "settings = { flavor = { kind = \"choice\", values = [] } }",
            "descriptor-setting-choice",
        ),
    ] {
        let mut files = example(false);
        files[0].1 = files[0].1.replace("api = 1", &format!("api = 1\n{new}\n"));
        assert_eq!(verify(&files, BOTH).err().unwrap().code, code, "{new}");
    }
}

/// The example descriptor extended with one own custom event, a hook
/// subscription to it and the entry block and handlers they join
/// with. The emit bodies of the handlers drive the emit checks.
fn custom_event_example() -> Files {
    let mut files = example(false);
    files[0].1 = files[0].1.replace(
        "capabilities = [draft_insert, session_status]",
        "capabilities = [draft_insert, session_status, hook_events, context]",
    );
    files[0].1 = files[0].1.replace(
        "api = 1",
        r#"api = 1
events = {
  "local-review:deploy-done" = { summary = "A deploy finished" }
}
hooks = {
  listen = { event = "local-review:deploy-done" },
}
"#,
    );
    files[1].1.push_str("hook listen { run = review.listen }\n");
    files[2]
        .1
        .push_str("fn listen(text: Str) -> List<ObserveEffect> = [note(text)]\n");
    files
}

#[test]
fn an_emit_of_an_undeclared_custom_event_is_refused_at_check() {
    let mut files = custom_event_example();
    files[2].1 = files[2].1.replace(
        "fn listen(text: Str) -> List<ObserveEffect> = [note(text)]",
        "fn listen(text: Str) -> List<ObserveEffect> = [note(text), emit(\"local-review:deploy-done\")]",
    );
    files[0].1 = files[0].1.replace(
        "events = {\n  \"local-review:deploy-done\" = { summary = \"A deploy finished\" }\n}\n",
        "",
    );
    let error = verify(&files, HOOKS).err().unwrap();
    assert_eq!(error.code, "declaration-emit");
    assert!(
        error
            .to_string()
            .contains("add it to the descriptor's events map"),
        "the refusal names the rule: {error}"
    );
}

#[test]
fn an_emit_of_a_declared_custom_event_passes_and_registers_it() {
    let mut files = custom_event_example();
    files[2].1 = files[2].1.replace(
        "fn listen(text: Str) -> List<ObserveEffect> = [note(text)]",
        "fn listen(text: Str) -> List<ObserveEffect> = [note(text), emit(\"local-review:deploy-done\")]",
    );
    let registration = verify(&files, HOOKS).unwrap();
    assert_eq!(
        registration
            .events
            .get("local-review:deploy-done")
            .map(String::as_str),
        Some("A deploy finished")
    );
}

#[test]
fn an_emit_event_must_be_a_string_literal() {
    let mut files = custom_event_example();
    files[2].1 = files[2].1.replace(
        "fn listen(text: Str) -> List<ObserveEffect> = [note(text)]",
        "fn listen(text: Str) -> List<ObserveEffect> = [note(text), emit(text)]",
    );
    let error = verify(&files, HOOKS).err().unwrap();
    assert_eq!(error.code, "declaration-emit");
    assert!(
        error.to_string().contains("literal"),
        "the refusal names the rule: {error}"
    );
}

#[test]
fn a_run_event_handler_reading_a_host_field_in_the_emitted_branch_fails_the_check() {
    let mut files = custom_event_example();
    files[1].1 = files[1].1.replace(
        "hook listen { run = review.listen }",
        "hook listen { run_event = review.listen }",
    );
    files[2].1 = files[2].1.replace(
        "fn listen(text: Str) -> List<ObserveEffect> = [note(text)]",
        "fn listen(input: HookInput) -> List<ObserveEffect> =\n  match input {\n    emitted(origin, emitter, event, matched, data) => [note(\"#{index}\")],\n    turn_end(index, had_tool_calls) => [note(\"#{index}\")],\n    _ => [],\n  }",
    );
    let error = verify(&files, HOOKS).err().unwrap();
    assert_eq!(error.code, "check", "{error}");
    assert!(
        error.locations.iter().any(|(code, _, _)| *code == "E0302"),
        "{error:?}"
    );
}

#[test]
fn a_custom_event_subscription_needs_the_context_capability() {
    const WITHOUT_CONTEXT: &[Capability] = &[
        Capability::DraftInsert,
        Capability::SessionStatus,
        Capability::HookEvents,
    ];
    let mut files = custom_event_example();
    files[2].1 = files[2].1.replace(
        "fn listen(text: Str) -> List<ObserveEffect> = [note(text)]",
        "fn listen(text: Str) -> List<ObserveEffect> = [note(text), emit(\"local-review:deploy-done\")]",
    );
    let mut stripped = files.clone();
    stripped[0].1 = stripped[0].1.replace(
        "capabilities = [draft_insert, session_status, hook_events, context]",
        "capabilities = [draft_insert, session_status, hook_events]",
    );
    let error = verify(&stripped, WITHOUT_CONTEXT).err().unwrap();
    assert_eq!(error.code(), "declaration-hook-capability");
    assert!(error.to_string().contains("context"), "{error}");
    verify(&files, HOOKS).unwrap();
}
