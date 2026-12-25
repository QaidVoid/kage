//! Rehearsal proofs over the assembled registry: typed command
//! invocation through the delivery path, key routing through bindings,
//! the observer runtime semantics and the four views, each from the
//! registry alone.

use std::fmt::Write as _;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kage_core::SessionId;
use kage_core::keymap::{MappingData, Mode, OWNER_DEFAULTS, RhsData, display_keys, parse_keys};
use kage_plugin::registry::{
    ArgsError, Availability, BindingDecl, Client, ClientScope, DEFAULT_LEADER, Fact, KeySource,
    ObserverDecl, PackageDeclarations, Registry, RhsDecl,
};
use kage_plugin::typed_input::api::example;
use kage_plugin::typed_input::extension::dispatch::Dispatcher;
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};
use stav::CancelToken;

use super::{
    KeyRoute, Observation, Resolved, host_registry, observe_key, resolve_invocation, route_key,
    views,
};
const WAIT: Duration = Duration::from_secs(5);

type Files = [(&'static str, String); 4];

/// The example package extended with a declared command (choice
/// argument, alias, condition), one terminal binding and one observer
/// whose verdict `watch_body` writes.
fn files(watch_body: &str) -> Files {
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
  { lhs = "<leader>r", mode = "n", client = "terminal", command = "summarize" },
]
observers = { watch = { } }
"#,
    );
    files[1]
        .1
        .push_str("observer watch { run = review.watch }\n");
    writeln!(
        files[2].1,
        "fn watch(key: Str) -> List<KeyEffect> = {watch_body}"
    )
    .expect("append the watch handler");
    files
}

/// Check `files` as a package under `owner`, exactly as the host loads
/// one: the manifest owner and the directory must agree, and the grants
/// come from the descriptor's own requests.
fn package(owner: &str, watch_body: &str) -> Prepared {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    let mut files = files(watch_body);
    files[3].1 = files[3].1.replace("local-review", owner);
    for (name, body) in files {
        fs::write(root.join(name), body).unwrap();
    }
    let (descriptor, revision) = inspect(&root, owner).unwrap();
    let grants = descriptor.requests.iter().copied().collect::<Vec<_>>();
    let consent = ConsentV1 {
        root: &root,
        owner,
        revision,
        grants: &grants,
    };
    Prepared::new(&consent, &[]).unwrap()
}

/// The compiled-in default keys a host feeds the registry: defaults
/// only, next to a command-line mapping, a Lua mapping and a user
/// mapping that have no registry form or stay out of the built-in
/// layer.
fn defaults() -> Vec<MappingData> {
    let mapping = |mode: &str, lhs: &str, rhs: RhsData, owner: &str| MappingData {
        mode: mode.to_owned(),
        lhs: lhs.to_owned(),
        rhs,
        desc: None,
        group: None,
        owner: owner.to_owned(),
    };
    vec![
        mapping(
            "n",
            "zz",
            RhsData::Action {
                name: "Cancel".into(),
                arg: None,
            },
            OWNER_DEFAULTS,
        ),
        mapping(
            "n",
            "<C-e>",
            RhsData::Action {
                name: "Scroll".into(),
                arg: Some(3),
            },
            OWNER_DEFAULTS,
        ),
        mapping("v", "x", RhsData::Nop, OWNER_DEFAULTS),
        mapping(
            "n",
            "<C-x>g",
            RhsData::Command {
                line: ":help".into(),
            },
            OWNER_DEFAULTS,
        ),
        mapping("n", "<F2>", RhsData::Lua { id: 7 }, "user"),
    ]
}

/// The host registry with the package merged as layer one.
fn registry_with(package: &Prepared) -> Registry {
    let mut registry = host_registry(&defaults()).unwrap();
    registry
        .merge_package(&package.registration().declarations, 1, DEFAULT_LEADER)
        .unwrap();
    registry
}

/// Deliver `key` through a registry that mirrors `packages` in load
/// order: the host defaults plus each package merged as its layer.
fn observe(
    packages: &[Arc<Prepared>],
    key: &str,
    source: KeySource,
    facts: impl Fn(Fact) -> bool + Copy,
    deadline: Instant,
    cancel: &CancelToken,
) -> Vec<Observation> {
    let mut registry = host_registry(&defaults()).unwrap();
    for (index, package) in packages.iter().enumerate() {
        registry
            .merge_package(
                &package.registration().declarations,
                (index as u64) + 1,
                DEFAULT_LEADER,
            )
            .expect("the rehearsal package merges");
    }
    observe_key(&registry, packages, key, source, facts, deadline, cancel)
}

fn deadline() -> Instant {
    Instant::now() + WAIT
}

#[test]
fn an_invocation_resolves_by_name_and_alias_and_runs_through_the_delivery_path() {
    let package = package("local-review", "[]");
    let registry = registry_with(&package);
    let resolve = |name: &str| resolve_invocation(&registry, name, &[("scope", "all")], |_| true);
    let by_name = resolve("local-review.summarize").unwrap();
    let by_alias = resolve("s").unwrap();
    let expected = Resolved {
        id: "local-review.summarize".into(),
        input: "scope=all".into(),
    };
    assert_eq!(by_name, expected);
    assert_eq!(by_alias, expected);
    // An unknown name is refused as unknown, not as a bad argument.
    assert!(matches!(
        resolve("missing"),
        Err(ArgsError::UnknownCommand { name }) if name == "missing"
    ));

    let mut host = Dispatcher::start().unwrap();
    host.install(vec![package]).unwrap();
    let binding = host.bind(SessionId::new()).unwrap();
    let request = host
        .user_command(&binding, &by_alias.id, &by_alias.input)
        .unwrap();
    let completion = host.wait(WAIT).unwrap();
    assert!(completion.request.same(&request));
    completion.result.unwrap();
    let mut delivered = false;
    host.deliver(&request, |session, batch| {
        assert_eq!(session, binding.session());
        let [proposal] = batch else {
            panic!("one proposal per invocation");
        };
        assert_eq!(proposal.owner, "local-review");
        assert_eq!(proposal.text, "Summarize scope=all");
        delivered = true;
    })
    .unwrap();
    assert!(delivered);
}

#[test]
fn the_invocation_is_offered_without_running_the_handler_on_the_caller() {
    let package = package("local-review", "[]");
    let registry = registry_with(&package);
    let resolved = resolve_invocation(
        &registry,
        "local-review.summarize",
        &[("scope", "mine")],
        |_| true,
    )
    .unwrap();
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![package]).unwrap();
    let binding = host.bind(SessionId::new()).unwrap();
    let offered = Instant::now();
    let _request = host
        .user_command(&binding, &resolved.id, &resolved.input)
        .unwrap();
    // Offering returns before any worker has evaluated the handler:
    // the session already holds its one pending slot.
    assert!(offered.elapsed() < Duration::from_secs(2));
    assert_eq!(
        host.user_command(&binding, &resolved.id, &resolved.input)
            .err()
            .unwrap()
            .code(),
        "dispatch-busy"
    );
    // The evaluation machinery lives on named workers, never on the
    // thread that offered the invocation.
    host.wait(WAIT).unwrap().result.unwrap();
    #[cfg(target_os = "linux")]
    {
        let workers = worker_names();
        assert!(
            workers.iter().any(|name| name == "stav-handler"),
            "no stav-handler worker among {workers:?}"
        );
    }
}

/// The names of every live thread, from the process task list. Only
/// read on Linux, where the task list exposes the worker names.
#[cfg(target_os = "linux")]
fn worker_names() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(std::path::Path::new("/proc/self/task")) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(comm) = fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        out.push(comm.trim_end().to_owned());
    }
    out
}

#[test]
fn a_key_dispatch_routes_through_a_binding_to_a_command_or_action() {
    let package = Arc::new(package("local-review", "[]"));
    let registry = registry_with(&package);
    let route = |mode: Mode, lhs: &str| {
        route_key(
            &registry,
            mode,
            Client::Terminal,
            &parse_keys(lhs, DEFAULT_LEADER).unwrap(),
            |_| true,
        )
    };
    // The package binding routes to its qualified command.
    assert_eq!(
        route(Mode::Normal, "<leader>r"),
        KeyRoute::Command {
            id: "local-review.summarize".into()
        }
    );
    // Built-in defaults route to the action, with its count when the
    // default carries one.
    assert_eq!(
        route(Mode::Normal, "<C-e>"),
        KeyRoute::Action {
            name: "Scroll",
            count: Some(3)
        }
    );
    assert_eq!(
        route(Mode::Normal, "zz"),
        KeyRoute::Action {
            name: "Cancel",
            count: None
        }
    );
    // A nop default swallows the key.
    assert_eq!(route(Mode::Visual, "x"), KeyRoute::Nop);
    // A command-line or Lua mapping has no registry form, and a
    // user-owned mapping is not part of the built-in layer: both stay
    // unbound here.
    assert_eq!(route(Mode::Normal, "<C-x>g"), KeyRoute::Unbound);
    assert_eq!(route(Mode::Normal, "<F2>"), KeyRoute::Unbound);
    // An unmapped Ctrl+Q stays unbound, so the host's quit hatch owns
    // it and no observer delivery follows.
    assert_eq!(route(Mode::Normal, "<C-q>"), KeyRoute::Unbound);
    // The desktop client does not see a terminal-only binding.
    assert_eq!(
        route_key(
            &registry,
            Mode::Normal,
            Client::Desktop,
            &parse_keys("<leader>r", DEFAULT_LEADER).unwrap(),
            |_| true,
        ),
        KeyRoute::Unbound
    );
}

#[test]
fn observers_run_in_load_order_and_the_first_consume_stops_the_rest() {
    let pass = Arc::new(package("alpha", "[]"));
    let consume = Arc::new(package("beta", "[consume]"));
    let token = CancelToken::new();
    let seen = |packages: &[Arc<Prepared>]| {
        observe(packages, "x", KeySource::User, |_| true, deadline(), &token)
    };
    // The consumer sits last: both run in load order and the key is
    // consumed at the end.
    let both = seen(&[Arc::clone(&pass), Arc::clone(&consume)]);
    assert_eq!(
        both.iter()
            .map(|o| (o.owner.as_str(), o.observer.as_str(), o.consumed))
            .collect::<Vec<_>>(),
        vec![("alpha", "watch", false), ("beta", "watch", true)]
    );
    // First consume wins: with the consumer first, the pass-through
    // package never runs.
    let first = seen(&[Arc::clone(&consume)]);
    assert_eq!(
        first
            .iter()
            .map(|o| (o.owner.as_str(), o.consumed))
            .collect::<Vec<_>>(),
        vec![("beta", true)]
    );
    // Every verdict ran on a named observer worker, never on the
    // calling thread.
    assert!(
        both.iter()
            .chain(first.iter())
            .all(|o| o.worker == "stav-observer"),
        "verdicts ran on {:?}",
        both.iter()
            .chain(first.iter())
            .map(|o| o.worker.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn pass_through_failed_and_late_observers_never_swallow_a_key() {
    let package = Arc::new(package("local-review", "[]"));
    let token = CancelToken::new();
    let run = |deadline, cancel: &CancelToken| {
        observe(
            &[Arc::clone(&package)],
            "x",
            KeySource::User,
            |_| true,
            deadline,
            cancel,
        )
    };
    // A pass-through verdict records a non-consuming observation.
    let seen = run(deadline(), &token);
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].consumed);
    // A late observer: its deadline already passed, so the call fails
    // and the key passes through instead of blocking input.
    let seen = run(Instant::now(), &token);
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].consumed);
    // A stopped call passes the key through the same way.
    let stopped = CancelToken::new();
    stopped.cancel();
    let seen = run(deadline(), &stopped);
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].consumed);
}

#[test]
fn an_observer_condition_that_does_not_hold_skips_the_observer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("local-review");
    fs::create_dir_all(root.join("modules")).unwrap();
    let mut files = files("[consume]");
    files[0].1 = files[0].1.replace(
        "observers = { watch = { } }",
        "observers = { watch = { when = [\"run_busy\"] } }",
    );
    for (name, body) in files {
        fs::write(root.join(name), body).unwrap();
    }
    let (descriptor, revision) = inspect(&root, "local-review").unwrap();
    let grants = descriptor.requests.iter().copied().collect::<Vec<_>>();
    let consent = ConsentV1 {
        root: &root,
        owner: "local-review",
        revision,
        grants: &grants,
    };
    let package = Arc::new(Prepared::new(&consent, &[]).unwrap());
    let token = CancelToken::new();
    let run = |answer: fn(Fact) -> bool| {
        observe(
            &[Arc::clone(&package)],
            "x",
            KeySource::User,
            answer,
            deadline(),
            &token,
        )
    };
    assert!(run(|fact| fact != Fact::RunBusy).is_empty());
    assert_eq!(run(|_| true).len(), 1);
}

#[test]
fn host_owned_and_pre_stage_keys_reach_zero_observers() {
    let package = Arc::new(package("local-review", "[consume]"));
    let token = CancelToken::new();
    let run = |source| {
        observe(
            &[Arc::clone(&package)],
            "y",
            source,
            |_| true,
            deadline(),
            &token,
        )
    };
    // The host-owned classes never deliver at all: an approval panel,
    // the recovery shell and a confidential or host-injected input.
    for source in [
        KeySource::ApprovalPrompt,
        KeySource::RecoveryShell,
        KeySource::Confidential,
    ] {
        assert!(!source.delivers());
        assert!(run(source).is_empty());
    }
    // The stages before the observer hook consume their keys without a
    // delivery: the registry leaves an unmapped Ctrl+Q unbound so the
    // quit hatch owns it, and a nop shadow is the host's to apply. The
    // rehearsal runtime has no other entry, so a key the host consumed
    // upstream cannot reach a handler here.
    let registry = registry_with(&package);
    let keys = parse_keys("<C-q>", DEFAULT_LEADER).unwrap();
    assert_eq!(
        route_key(&registry, Mode::Normal, Client::Terminal, &keys, |_| true),
        KeyRoute::Unbound
    );
    let shadow = parse_keys("x", DEFAULT_LEADER).unwrap();
    assert_eq!(
        route_key(&registry, Mode::Visual, Client::Terminal, &shadow, |_| true),
        KeyRoute::Nop
    );
    // A plain user key is the one source that delivers.
    assert_eq!(
        run(KeySource::User).len(),
        1,
        "a user key reaches the consume-all observer"
    );
}

#[test]
fn a_later_layers_observer_removal_stops_the_delivery() {
    let alpha = Arc::new(package("alpha", "[consume]"));
    let token = CancelToken::new();
    let run = |registry: &Registry| {
        observe_key(
            registry,
            &[Arc::clone(&alpha)],
            "x",
            KeySource::User,
            |_| true,
            deadline(),
            &token,
        )
    };
    let removal = PackageDeclarations {
        owner: "beta".to_owned(),
        commands: Vec::new(),
        bindings: Vec::new(),
        observers: vec![ObserverDecl {
            name: "alpha.watch".to_owned(),
            handler: None,
            condition: Availability::always(),
            remove: true,
        }],
    };
    let mut without = host_registry(&defaults()).unwrap();
    without
        .merge_package(&alpha.registration().declarations, 1, DEFAULT_LEADER)
        .unwrap();
    let mut with = without.clone();
    with.merge_package(&removal, 2, DEFAULT_LEADER).unwrap();
    // With the removal layer, the merged registry serves no observer:
    // nothing runs and nothing consumes.
    assert!(run(&with).is_empty());
    // Without it, the observer still delivers and consumes.
    let seen = run(&without);
    assert_eq!(seen.len(), 1);
    assert!(seen[0].consumed);
}

#[test]
fn an_invocation_is_refused_when_its_availability_does_not_hold() {
    let package = package("local-review", "[]");
    let registry = registry_with(&package);
    // The declared summarize command carries `when = ["run_idle"]`.
    assert!(matches!(
        resolve_invocation(
            &registry,
            "local-review.summarize",
            &[("scope", "all")],
            |fact| fact != Fact::RunIdle,
        ),
        Err(ArgsError::Unavailable { command }) if command == "local-review.summarize"
    ));
    assert!(
        resolve_invocation(
            &registry,
            "local-review.summarize",
            &[("scope", "all")],
            |_| true,
        )
        .is_ok()
    );
    // A built-in command carries no condition, so busy facts still
    // serve it.
    assert!(resolve_invocation(&registry, "quit", &[], |_| false).is_ok());
}

#[test]
fn a_route_is_refused_when_the_binding_availability_does_not_hold() {
    let declarations = PackageDeclarations {
        owner: "alpha".to_owned(),
        commands: Vec::new(),
        bindings: vec![BindingDecl {
            lhs: "<C-g>p".to_owned(),
            mode: Mode::Global,
            client: ClientScope::Both,
            rhs: RhsDecl::Nop,
            availability: Availability::new([Fact::PlanMode]),
        }],
        observers: Vec::new(),
    };
    let mut registry = host_registry(&defaults()).unwrap();
    registry
        .merge_package(&declarations, 1, DEFAULT_LEADER)
        .expect("the guarded binding merges");
    let keys = parse_keys("<C-g>p", DEFAULT_LEADER).unwrap();
    assert_eq!(
        route_key(
            &registry,
            Mode::Global,
            Client::Terminal,
            &keys,
            |fact| fact == Fact::PlanMode
        ),
        KeyRoute::Nop
    );
    assert_eq!(
        route_key(&registry, Mode::Global, Client::Terminal, &keys, |_| false),
        KeyRoute::Unbound
    );
}

#[test]
fn the_slash_view_lists_every_command_with_its_typed_arguments() {
    let package = Arc::new(package("local-review", "[]"));
    let registry = registry_with(&package);
    let view = views(&registry);
    let summarize = view
        .slash
        .iter()
        .find(|row| row.id == "local-review.summarize")
        .expect("the package command is listed");
    assert_eq!(summarize.aliases, vec!["s".to_owned()]);
    assert_eq!(summarize.description, "Summarize the review");
    assert_eq!(summarize.when, vec!["run_idle".to_owned()]);
    assert_eq!(summarize.layer, 1);
    assert_eq!(summarize.owner, "local-review");
    let [scope] = summarize.args.as_slice() else {
        panic!("one declared argument");
    };
    assert_eq!(scope.name, "scope");
    assert_eq!(scope.kind, "choice");
    assert_eq!(scope.values, vec!["all".to_owned(), "mine".to_owned()]);
    assert!(!scope.optional);
    // The built-in layer is listed beside it, with a TUI alias and its
    // provenance.
    let quit = view
        .slash
        .iter()
        .find(|row| row.id == "quit")
        .expect("the built-in command is listed");
    assert_eq!(quit.aliases, vec!["q".to_owned()]);
    assert_eq!(quit.layer, 0);
    assert_eq!(quit.owner, "builtin");
    assert_eq!(quit.when, Vec::<String>::new());
}

#[test]
fn the_keymap_view_lists_bindings_with_their_provenance() {
    let package = Arc::new(package("local-review", "[]"));
    let registry = registry_with(&package);
    let view = views(&registry);
    let bound = view
        .keymap
        .iter()
        .find(|row| row.lhs == "<leader>r")
        .expect("the package binding is listed");
    assert_eq!(bound.mode, "n");
    let expanded = parse_keys("<leader>r", DEFAULT_LEADER).unwrap();
    assert_eq!(bound.keys, display_keys(&expanded));
    assert_eq!(bound.client, "terminal");
    assert_eq!(bound.when, Vec::<String>::new());
    assert_eq!(bound.layer, 1);
    assert_eq!(bound.owner, "local-review");
    assert_eq!(
        bound.rhs,
        super::RhsRow::Command {
            id: "local-review.summarize".into()
        }
    );
    // The built-in defaults sit beside it at layer zero, and a nop
    // default renders as a nop.
    let cancel = view
        .keymap
        .iter()
        .find(|row| row.lhs == "zz")
        .expect("the built-in default is listed");
    assert_eq!(cancel.layer, 0);
    assert_eq!(cancel.owner, "builtin");
    assert_eq!(cancel.client, "both");
    assert_eq!(
        cancel.rhs,
        super::RhsRow::Action {
            name: "Cancel".into(),
            count: None
        }
    );
    let nop = view
        .keymap
        .iter()
        .find(|row| row.lhs == "x" && row.mode == "v")
        .expect("the nop default is listed");
    assert_eq!(nop.rhs, super::RhsRow::Nop);
    // Mappings without a registry form are absent.
    assert!(view.keymap.iter().all(|row| row.lhs != "<C-x>g"));
    assert!(view.keymap.iter().all(|row| row.lhs != "<F2>"));
}

#[test]
fn the_desktop_view_lists_the_desktop_reachable_bindings() {
    let package = Arc::new(package("local-review", "[]"));
    let registry = registry_with(&package);
    let view = views(&registry);
    // The terminal-only package binding stays out; the both-client
    // defaults are the desktop shortcuts.
    assert!(view.desktop.iter().all(|row| row.lhs != "<leader>r"));
    assert!(view.desktop.iter().any(|row| row.lhs == "zz"));
    assert!(view.desktop.iter().all(|row| row.client != "terminal"));
}

#[test]
fn the_help_view_lists_commands_and_actions_with_default_keys() {
    let package = Arc::new(package("local-review", "[]"));
    let registry = registry_with(&package);
    let view = views(&registry);
    let scroll = view
        .help
        .actions
        .iter()
        .find(|row| row.name == "Scroll")
        .expect("every action is listed");
    assert!(scroll.takes_arg);
    assert_eq!(
        scroll.doc,
        "Scroll the conversation by a line count (negative scrolls up)."
    );
    assert_eq!(scroll.default_keys, vec!["<C-e>".to_owned()]);
    let help = view
        .help
        .commands
        .iter()
        .find(|row| row.id == "help")
        .expect("the built-in command is listed");
    assert!(help.args.is_empty());
    assert!(
        view.help
            .commands
            .iter()
            .any(|row| row.id == "local-review.summarize"),
        "the package command is listed with its arguments"
    );
    // The view is data the host can hand a client as it is.
    let json = serde_json::to_value(&view).unwrap();
    assert!(json["help"]["commands"].is_array());
    assert!(json["help"]["actions"].is_array());
}
