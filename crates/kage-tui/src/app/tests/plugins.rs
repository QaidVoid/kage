//! Plugin commands, hot reload snapshots and the plugin session list.

use super::*;

#[test]
fn plugin_command_alias_resolves_to_canonical_invoke() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_plugin_commands(vec![PluginCommand {
        name: "git-status".into(),
        aliases: vec!["gst".into(), "gs".into()],
        is_override: false,
        description: "show git status".into(),
        args: Vec::new(),
    }]);
    let registry = app.command_registry();
    let res = app.run_command_validated("gst --short", &registry);
    assert!(matches!(res, CommandResult::Done(None)));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::InvokePluginCommand { name, args } => {
            assert_eq!(name, "git-status", "alias mapped to canonical");
            assert_eq!(args, "--short");
        }
        other => panic!("expected InvokePluginCommand, got {other:?}"),
    }
}

#[test]
fn a_command_named_like_a_builtin_runs_under_its_other_name() {
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(shared_buffer(), tx);
    app.set_plugin_commands(vec![PluginCommand {
        name: "help".into(),
        aliases: vec!["greeter.help".into(), "q".into()],
        is_override: false,
        description: "greets".into(),
        args: Vec::new(),
    }]);
    let registry = app.command_registry();
    app.run_command_validated("help", &registry);
    app.run_command_validated("greeter.help", &registry);
    let ran = rx.try_iter().find_map(|request| match request {
        RunRequest::InvokePluginCommand { name, .. } => Some(name),
        _ => None,
    });
    assert_eq!(ran.as_deref(), Some("greeter.help"));
    assert!(app.plugin_command_aliases.is_empty(), "/q still quits");
}

#[test]
fn set_plugin_commands_reuses_leaked_specs_on_unchanged_reload() {
    let buffer = shared_buffer();
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    let cmd = || PluginCommand {
        name: "greet".into(),
        aliases: vec!["hi".into()],
        is_override: false,
        description: "say hello".into(),
        args: vec![crate::command::OwnedArgSpec::Text {
            name: "who".into(),
            optional: false,
            hint: "<who>".into(),
        }],
    };
    app.set_plugin_commands(vec![cmd()]);
    let first = app.plugin_command_specs[0];
    assert_eq!(app.plugin_commands_leaked.len(), 1);

    // Re-registering an identical set (the hot-reload case) reuses
    // the leaked spec instead of leaking a second copy.
    app.set_plugin_commands(vec![cmd()]);
    assert!(
        std::ptr::eq(app.plugin_command_specs[0], first),
        "equal reload reuses the leaked spec"
    );
    assert_eq!(app.plugin_commands_leaked.len(), 1);

    // A changed command leaks one fresh spec, which the next
    // unchanged reload then reuses.
    let mut changed = cmd();
    changed.description = "say hello loudly".into();
    app.set_plugin_commands(vec![changed.clone()]);
    assert_eq!(app.plugin_commands_leaked.len(), 2);
    assert!(!std::ptr::eq(app.plugin_command_specs[0], first));
    app.set_plugin_commands(vec![changed]);
    assert_eq!(app.plugin_commands_leaked.len(), 2);
}

#[test]
fn override_command_shadows_builtin_and_dispatches_first() {
    let buffer = shared_buffer();
    let (tx, rx) = mpsc::channel();
    let mut app = app_with_defaults(buffer, tx);
    app.set_plugin_commands(vec![PluginCommand {
        name: "help".into(),
        aliases: Vec::new(),
        is_override: true,
        description: "my help".into(),
        args: Vec::new(),
    }]);
    assert_eq!(
        app.plugin_commands.len(),
        1,
        "override kept despite builtin"
    );
    let registry = app.command_registry();
    let res = app.run_command_validated("help", &registry);
    assert!(matches!(res, CommandResult::Done(None)));
    match rx.recv_timeout(Duration::from_millis(100)).unwrap() {
        RunRequest::InvokePluginCommand { name, .. } => {
            assert_eq!(name, "help", "override won over builtin :help");
        }
        other => panic!("expected plugin invoke, got {other:?}"),
    }
}
