//! Scoped-command behavior on a mounted native shell app: the gesture
//! snapshot, the raced draft, the held proposal, session switches,
//! cancellation, generation retirement, and the notices.

use std::fmt::Write as _;
use std::fs;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kage_core::SessionId;
use kage_core::config::composition::Environment;
use kage_core::keymap::parse_key;
use kage_core::sync::lock;
use kage_plugin::SharedUiState;
use kage_plugin::typed_input::CommandIds;
use kage_plugin::typed_input::api::{Capability, Profile, example};
use kage_plugin::typed_input::extension::state::Scope;
use kage_plugin::typed_input::extension::{ConsentV1, Prepared, inspect};
use kage_plugin::typed_input::settings::{Roots, Settings};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::super::{PackageKeys, Shell, StagedReload};
use crate::app::{App, Routed, RunRequest};
use crate::events::shared_buffer;
use crate::keymap::event_from_key;
use crate::toast::ToastKind;

fn key(text: &str) -> ratatui::crossterm::event::KeyEvent {
    event_from_key(parse_key(text).unwrap())
}

fn settings(bindings: &[(&str, &str)]) -> Settings {
    let mut user = String::from("keybindings = {bindings = {\n");
    for (keys, id) in bindings {
        let _ = writeln!(user, "\"{keys}\" = \"{id}\"");
    }
    user.push_str("}}\n");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("kage.config.stav"), &user).unwrap();
    fs::create_dir(root.join(".kage")).unwrap();
    fs::write(root.join(".kage/kage.config.stav"), "").unwrap();
    let ids: Vec<&str> = bindings.iter().map(|(_, id)| *id).collect();
    Roots {
        user: Some(root),
        project: Some(root),
        managed: None,
    }
    .resolve(
        &Environment::default(),
        CommandIds {
            user: &ids,
            project: &["native.scroll"],
        },
        &[],
        &[],
    )
    .unwrap()
}

fn program_with(owner: &str, replaces: &[(&str, String)]) -> Prepared {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    let mut files = example(false);
    files[3].1 = files[3].1.replace("local-review", owner);
    for (_, body) in &mut files {
        for (from, to) in replaces {
            *body = body.replace(from, to);
        }
    }
    for (name, body) in &files {
        fs::write(root.join(name), body).unwrap();
    }
    let (descriptor, revision) = inspect(&root, owner).unwrap();
    let grants = descriptor.requests.iter().copied().collect::<Vec<_>>();
    assert!(grants.contains(&Capability::DraftInsert));
    Prepared::new(
        &ConsentV1 {
            root: &root,
            owner,
            revision,
            grants: &grants,
        },
        &[],
    )
    .unwrap()
}

fn program(owner: &str) -> Prepared {
    program_with(owner, &[])
}

/// A package whose command fails at run time with an oversized result.
fn failing_program(owner: &str) -> Prepared {
    let big = "z".repeat(700);
    program_with(
        owner,
        &[(
            "insert(\"Summarize #{scope}\")",
            format!("insert(\"{big}\")"),
        )],
    )
}

fn shell(bindings: &[(&str, &str)], packages: &[&Prepared]) -> Shell {
    let settings = settings(bindings);
    let keys: Vec<PackageKeys> = packages
        .iter()
        .map(|program| PackageKeys {
            program,
            defaults: &[],
        })
        .collect();
    Shell::build(&settings, &keys, 0, |_| panic!("bundled theme")).unwrap()
}

fn mounted_app(
    shell: Shell,
    packages: Vec<Prepared>,
    session: SessionId,
) -> (App, mpsc::Receiver<RunRequest>) {
    let (tx, rx) = mpsc::channel();
    let mut app = App::from_shell(shared_buffer(), tx, shell, SharedUiState::default());
    app.mount_commands(packages, session).unwrap();
    (app, rx)
}

fn plain_app(shell: Shell) -> (App, mpsc::Receiver<RunRequest>) {
    let (tx, rx) = mpsc::channel();
    let app = App::from_shell(shared_buffer(), tx, shell, SharedUiState::default());
    (app, rx)
}

fn rx_idle(rx: &mpsc::Receiver<RunRequest>) -> bool {
    matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty))
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        app.handle_key(key(&c.to_string()));
    }
}

fn gesture(app: &mut App, keys: &str) {
    let routed = app.route_editor_key(key(keys), Instant::now());
    assert_eq!(routed.len(), 1, "expected one routed shortcut: {routed:?}");
    app.apply_routed(routed);
}

fn drain(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.extension_pending() {
        assert!(Instant::now() < deadline, "work never drained");
        app.tick_commands();
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn rendered(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let mut rows = Vec::new();
    for y in 0..buffer.area.height {
        let mut row = String::new();
        for x in 0..buffer.area.width {
            row.push_str(buffer[(x, y)].symbol());
        }
        rows.push(row.trim_end().to_owned());
    }
    rows
}

fn held_scope(session: SessionId) -> Scope {
    Scope::new("alpha", Profile::ExtensionV1, session, 0, 1)
}

#[test]
fn an_expired_held_proposal_is_reported_and_released() {
    let alpha = program("alpha");
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let session = SessionId::new();
    let (mut app, rx) = mounted_app(shell, vec![alpha], session);
    type_text(&mut app, "first");
    gesture(&mut app, "<F5>");
    type_text(&mut app, "x");
    drain(&mut app);
    // The repeat press queues the replay of the held proposal.
    gesture(&mut app, "<F5>");
    assert!(app.extension_pending());
    // A generation change retires the scope the replay would read, so
    // the queued replay reports the expiry and releases the held
    // reference instead of failing silently.
    app.reload_extension_commands(vec![program("alpha")])
        .unwrap();
    drain(&mut app);
    assert!(!app.extension_pending());
    let commands = app.extensions.as_ref().unwrap();
    assert!(commands.held.is_none());
    let notifications = lock(app.toasts.as_ref().unwrap());
    let last = notifications.history.back().unwrap();
    assert_eq!(last.kind, ToastKind::Warning);
    assert!(last.text.contains("held proposal expired"), "{}", last.text);
    assert!(!last.text.contains("first"), "{}", last.text);
    assert!(rx_idle(&rx));
}

#[test]
fn an_unchanged_draft_takes_the_proposal_at_the_gesture_cursor() {
    let alpha = program("alpha");
    let revision = alpha.registration().revision;
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let session = SessionId::new();
    let (mut app, rx) = mounted_app(shell, vec![alpha], session);
    type_text(&mut app, "hello");
    let routed = app.route_editor_key(key("<F5>"), Instant::now());
    assert_eq!(
        routed,
        vec![Routed::Extension {
            id: "alpha.summarize".into(),
            revision,
        }]
    );
    app.apply_routed(routed);
    assert!(app.extension_pending());
    assert_eq!(app.input.text(), "hello");
    drain(&mut app);
    assert_eq!(app.input.text(), "helloSummarize hello");
    assert!(!app.extension_pending());
    assert!(rx_idle(&rx));
    assert!(lock(&app.buffer).blocks().is_empty());
    let notifications = lock(app.toasts.as_ref().unwrap());
    assert!(notifications.active.is_empty());
    assert!(notifications.history.is_empty());
}

#[test]
fn a_raced_draft_is_kept_and_the_proposal_stays_recoverable() {
    let alpha = program("alpha");
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let session = SessionId::new();
    let (mut app, rx) = mounted_app(shell, vec![alpha], session);
    type_text(&mut app, "first");
    gesture(&mut app, "<F5>");
    type_text(&mut app, "x");
    drain(&mut app);
    assert_eq!(app.input.text(), "firstx");
    let notifications = lock(app.toasts.as_ref().unwrap());
    assert_eq!(notifications.history.len(), 1);
    let entry = notifications.history.front().unwrap();
    assert_eq!(entry.kind, ToastKind::Info);
    assert!(entry.text.contains("held proposal"), "{}", entry.text);
    assert!(!entry.text.contains("first"), "{}", entry.text);
    drop(notifications);
    let held = app
        .extensions
        .as_mut()
        .unwrap()
        .state
        .take_held(&held_scope(session))
        .unwrap();
    assert_eq!(held.text, "Summarize first");
    assert!(lock(&app.buffer).blocks().is_empty());
    assert!(rx_idle(&rx));
}

#[test]
fn pressing_the_shortcut_again_applies_the_held_proposal() {
    let alpha = program("alpha");
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let session = SessionId::new();
    let (mut app, _rx) = mounted_app(shell, vec![alpha], session);
    type_text(&mut app, "first");
    gesture(&mut app, "<F5>");
    type_text(&mut app, "x");
    drain(&mut app);
    gesture(&mut app, "<F5>");
    drain(&mut app);
    assert_eq!(app.input.text(), "firstxSummarize first");
    assert!(
        app.extensions
            .as_mut()
            .unwrap()
            .state
            .take_held(&held_scope(session))
            .is_none()
    );
    assert_eq!(lock(app.toasts.as_ref().unwrap()).history.len(), 1);
}

#[test]
fn the_command_route_reaches_the_same_scoped_path() {
    let alpha = program("alpha");
    let revision = alpha.registration().revision;
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let (mut app, rx) = mounted_app(shell, vec![alpha], SessionId::new());
    type_text(&mut app, "mid");
    app.run_extension_command("alpha.summarize", revision);
    drain(&mut app);
    assert_eq!(app.input.text(), "midSummarize mid");
    assert!(lock(app.toasts.as_ref().unwrap()).history.is_empty());
    assert!(rx_idle(&rx));
    assert!(lock(&app.buffer).blocks().is_empty());
}

#[test]
fn switching_sessions_cancels_pending_work_and_scopes_stay_apart() {
    let alpha = program("alpha");
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let parent = SessionId::new();
    let child = SessionId::new();
    let (mut app, rx) = mounted_app(shell, vec![alpha], parent);
    type_text(&mut app, "one");
    gesture(&mut app, "<F5>");
    app.switch_extension_session(child);
    drain(&mut app);
    assert_eq!(app.input.text(), "one");
    assert!(lock(app.toasts.as_ref().unwrap()).history.is_empty());
    assert!(rx_idle(&rx));
    gesture(&mut app, "<F5>");
    drain(&mut app);
    assert_eq!(app.input.text(), "oneSummarize one");
    app.switch_extension_session(parent);
    type_text(&mut app, "two");
    gesture(&mut app, "<F5>");
    drain(&mut app);
    assert_eq!(
        app.input.text(),
        "oneSummarize onetwoSummarize oneSummarize onetwo"
    );
    let child_scope = Scope::new("alpha", Profile::ExtensionV1, child, 0, 1);
    let parent_scope = Scope::new("alpha", Profile::ExtensionV1, parent, 1, 1);
    let commands = app.extensions.as_ref().unwrap();
    assert_eq!(commands.state.entry(&child_scope).unwrap().runs, 1);
    assert_eq!(commands.state.entry(&parent_scope).unwrap().runs, 1);
    assert!(
        commands
            .state
            .entry(&Scope::new("alpha", Profile::ExtensionV1, parent, 0, 1))
            .is_none()
    );
    assert!(
        commands
            .state
            .entry(&Scope::new("alpha", Profile::ExtensionV1, child, 1, 1))
            .is_none()
    );
}

#[test]
fn cancelling_the_pending_command_keeps_the_slot_until_drained() {
    let alpha = program("alpha");
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let (mut app, rx) = mounted_app(shell, vec![alpha], SessionId::new());
    type_text(&mut app, "keep");
    gesture(&mut app, "<F5>");
    app.cancel_extension_command();
    drain(&mut app);
    assert_eq!(app.input.text(), "keep");
    assert!(lock(app.toasts.as_ref().unwrap()).history.is_empty());
    assert!(rx_idle(&rx));
    gesture(&mut app, "<F5>");
    drain(&mut app);
    assert_eq!(app.input.text(), "keepSummarize keep");
}

#[test]
fn a_generation_change_retires_held_state_and_refuses_stale_identities() {
    let alpha = program("alpha");
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let session = SessionId::new();
    let (mut app, _rx) = mounted_app(shell, vec![alpha], session);
    type_text(&mut app, "a");
    gesture(&mut app, "<F5>");
    type_text(&mut app, "b");
    drain(&mut app);
    assert!(
        app.extensions
            .as_ref()
            .unwrap()
            .state
            .entry(&held_scope(session))
            .unwrap()
            .held
            .is_some()
    );
    app.reload_extension_commands(vec![program("alpha")])
        .unwrap();
    assert!(
        app.extensions
            .as_mut()
            .unwrap()
            .state
            .take_held(&held_scope(session))
            .is_none()
    );
    let before = lock(app.toasts.as_ref().unwrap()).history.len();
    gesture(&mut app, "<F5>");
    assert!(!app.extension_pending());
    drain(&mut app);
    assert_eq!(app.input.text(), "ab");
    let notifications = lock(app.toasts.as_ref().unwrap());
    assert_eq!(notifications.history.len(), before + 1);
    let entry = notifications.history.back().unwrap();
    assert_eq!(entry.kind, ToastKind::Warning);
    assert!(
        entry.text.contains("changed since the shortcut was bound"),
        "{}",
        entry.text
    );
}

#[test]
fn notices_keep_level_and_text_once_without_reaching_the_transcript() {
    let alpha = program("alpha");
    let zeta = failing_program("zeta");
    let shell = shell(
        &[("<F5>", "alpha.summarize"), ("<F6>", "zeta.summarize")],
        &[&alpha, &zeta],
    );
    let (mut app, rx) = mounted_app(shell, vec![alpha, zeta], SessionId::new());
    gesture(&mut app, "<F5>");
    gesture(&mut app, "<F5>");
    drain(&mut app);
    type_text(&mut app, "x");
    gesture(&mut app, "<F5>");
    type_text(&mut app, "y");
    drain(&mut app);
    gesture(&mut app, "<F5>");
    drain(&mut app);
    gesture(&mut app, "<F6>");
    drain(&mut app);
    let notifications = lock(app.toasts.as_ref().unwrap());
    let kinds: Vec<ToastKind> = notifications.history.iter().map(|n| n.kind).collect();
    assert_eq!(
        kinds,
        [ToastKind::Warning, ToastKind::Info, ToastKind::Error]
    );
    assert_eq!(notifications.history.len(), 3);
    assert_eq!(notifications.unread_count(), 2);
    assert!(
        notifications
            .history
            .iter()
            .all(|n| n.kind != ToastKind::Success)
    );
    for entry in &notifications.history {
        assert!(!entry.text.is_empty());
    }
    drop(notifications);
    assert!(rx_idle(&rx));
    assert!(lock(&app.buffer).blocks().is_empty());
    app.open_notifications();
    let rows = rendered(&mut app, 80, 24);
    assert!(rows.iter().any(|row| row.contains("WARNING")), "{rows:?}");
    assert!(
        rows.iter()
            .any(|row| row.contains("the command failed to finish")),
        "{rows:?}"
    );
    assert!(lock(&app.buffer).blocks().is_empty());
}

#[test]
fn without_a_mounted_host_extension_shortcuts_stay_refused() {
    let alpha = program("alpha");
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let (mut app, rx) = plain_app(shell);
    gesture(&mut app, "<F5>");
    assert!(!app.extension_pending());
    let notifications = lock(app.toasts.as_ref().unwrap());
    assert_eq!(notifications.history.len(), 1);
    let entry = notifications.history.front().unwrap();
    assert_eq!(entry.kind, ToastKind::Error);
    assert_eq!(
        entry.text,
        "Extension commands are unavailable in this session."
    );
    drop(notifications);
    assert!(rx_idle(&rx));
}

/// The scope of the first run of one session under `generation`.
fn held_scope_at(session: SessionId, generation: u64) -> Scope {
    Scope::new("alpha", Profile::ExtensionV1, session, 0, generation)
}

/// One prepared package under `parent/<owner>`, re-preparable from the
/// same directory so repeated preparations carry one revision.
fn prepared_at(parent: &std::path::Path, owner: &str) -> Prepared {
    let root = parent.join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    let mut files = example(false);
    files[3].1 = files[3].1.replace("local-review", owner);
    for (name, body) in &files {
        fs::write(root.join(name), body).unwrap();
    }
    let (descriptor, revision) = inspect(&root, owner).unwrap();
    let grants = descriptor.requests.iter().copied().collect::<Vec<_>>();
    Prepared::new(
        &ConsentV1 {
            root: &root,
            owner,
            revision,
            grants: &grants,
        },
        &[],
    )
    .unwrap()
}

/// A staging whose settings document carries `bindings` and `theme`,
/// resolved from `root` so repeated calls with identical inputs hash
/// the same fingerprint. Returns the refusal when any input fails.
fn stage_at(
    root: &std::path::Path,
    bindings: &[(&str, &str)],
    theme: Option<&str>,
    packages: Vec<Prepared>,
) -> Result<StagedReload, String> {
    let mut user = String::new();
    if let Some(theme) = theme {
        let _ = writeln!(user, "ui = {{ theme = \"{theme}\" }}");
    }
    if !bindings.is_empty() {
        user.push_str("keybindings = {bindings = {\n");
        for (keys, id) in bindings {
            let _ = writeln!(user, "\"{keys}\" = \"{id}\"");
        }
        user.push_str("}}\n");
    }
    fs::create_dir_all(root.join(".kage")).unwrap();
    fs::write(root.join("kage.config.stav"), &user).unwrap();
    fs::write(root.join(".kage/kage.config.stav"), "").unwrap();
    let ids: Vec<&str> = bindings.iter().map(|(_, id)| *id).collect();
    let defaults = packages.iter().map(|_| Vec::new()).collect();
    StagedReload::stage(
        &Roots {
            user: Some(root),
            managed: None,
            project: Some(root),
        },
        &Environment::default(),
        CommandIds {
            user: &ids,
            project: &["native.scroll"],
        },
        &[],
        &[],
        None,
        0,
        packages,
        defaults,
    )
}

/// Mount a native shell whose inputs equal `staged`, then land one
/// staged reload so the installed generation carries a fingerprint.
/// Later identical stagings can meet it.
fn mounted_over_staged(
    staged: StagedReload,
    packages: Vec<Prepared>,
    session: SessionId,
) -> (App, mpsc::Receiver<RunRequest>) {
    let (mut app, rx) = mounted_app(staged.build_shell().unwrap(), packages, session);
    app.reload_native_shell(staged).unwrap();
    (app, rx)
}

#[test]
fn an_identical_staged_reload_reports_and_keeps_the_running_generation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    let packages = dir.path().join("packages");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&packages).unwrap();
    let session = SessionId::new();
    let staged = |packages: Vec<Prepared>| {
        stage_at(&root, &[("<F5>", "alpha.summarize")], None, packages).unwrap()
    };
    let (mut app, _rx) = mounted_over_staged(
        staged(vec![prepared_at(&packages, "alpha")]),
        vec![prepared_at(&packages, "alpha")],
        session,
    );
    let commands = app.extensions.as_ref().unwrap();
    assert_eq!(commands.generation, 2);

    // A raced gesture holds a proposal under the running generation.
    type_text(&mut app, "a");
    gesture(&mut app, "<F5>");
    type_text(&mut app, "b");
    drain(&mut app);
    assert!(
        app.extensions
            .as_ref()
            .unwrap()
            .state
            .entry(&held_scope_at(session, 2))
            .unwrap()
            .held
            .is_some()
    );

    // An identical staging reports and swaps nothing: no revoke, no
    // generation change, no retirement, and the held proposal stays.
    let before = lock(app.toasts.as_ref().unwrap()).history.len();
    assert!(
        !app.reload_native_shell(staged(vec![prepared_at(&packages, "alpha")]))
            .unwrap()
    );
    let commands = app.extensions.as_ref().unwrap();
    assert_eq!(commands.generation, 2);
    assert!(
        commands
            .state
            .entry(&held_scope_at(session, 2))
            .unwrap()
            .held
            .is_some()
    );
    let notifications = lock(app.toasts.as_ref().unwrap());
    assert_eq!(notifications.history.len(), before + 1);
    let entry = notifications.history.back().unwrap();
    assert_eq!(entry.kind, ToastKind::Info);
    let text = entry.text.clone();
    drop(notifications);
    assert!(text.contains("unchanged"), "{text}");

    // The held proposal still applies on the repeat gesture.
    gesture(&mut app, "<F5>");
    drain(&mut app);
    assert_eq!(app.input.text(), "abSummarize a");
}

#[test]
fn a_changed_staged_reload_swaps_the_shell() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    let packages = dir.path().join("packages");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&packages).unwrap();
    let session = SessionId::new();
    let staged = |bindings: &[(&str, &str)], theme: Option<&str>, packages: Vec<Prepared>| {
        stage_at(&root, bindings, theme, packages).unwrap()
    };
    let (mut app, _rx) = mounted_over_staged(
        staged(
            &[("<F5>", "alpha.summarize")],
            Some("kage-shadow"),
            vec![prepared_at(&packages, "alpha")],
        ),
        vec![prepared_at(&packages, "alpha")],
        session,
    );
    assert_eq!(
        lock(app.highlights.as_ref().unwrap()).theme(),
        "kage-shadow"
    );

    let changed = staged(
        &[("<F5>", "alpha.summarize"), ("<F6>", "alpha.summarize")],
        Some("kimi-dark"),
        vec![prepared_at(&packages, "alpha")],
    );
    assert!(app.reload_native_shell(changed).unwrap());
    assert_eq!(app.extensions.as_ref().unwrap().generation, 3);
    assert_eq!(lock(app.highlights.as_ref().unwrap()).theme(), "kimi-dark");
    assert_eq!(
        lock(&app.options).get("theme"),
        Some(&kage_core::options::OptionValue::Str("kimi-dark".into()))
    );

    // The new binding serves gestures against the new generation.
    type_text(&mut app, "go");
    gesture(&mut app, "<F6>");
    drain(&mut app);
    assert_eq!(app.input.text(), "goSummarize go");
}

#[test]
fn a_refused_staged_install_keeps_the_running_shell() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    let packages = dir.path().join("packages");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&packages).unwrap();
    let session = SessionId::new();
    let staged = |packages: Vec<Prepared>| {
        stage_at(
            &root,
            &[("<F5>", "alpha.summarize")],
            Some("kage-shadow"),
            packages,
        )
        .unwrap()
    };
    let (mut app, _rx) = mounted_over_staged(
        staged(vec![prepared_at(&packages, "alpha")]),
        vec![prepared_at(&packages, "alpha")],
        session,
    );
    type_text(&mut app, "kept");
    gesture(&mut app, "<F5>");
    drain(&mut app);
    assert_eq!(app.input.text(), "keptSummarize kept");
    let generation = app.extensions.as_ref().unwrap().generation;

    // Two packages with one owner refuse the whole generation at the
    // dispatcher, so nothing of the staged shell applies.
    let refused = staged(vec![
        prepared_at(&packages, "alpha"),
        prepared_at(&packages, "alpha"),
    ]);
    let error = app.reload_native_shell(refused).unwrap_err();
    assert_eq!(error, "preview-duplicate-owner");
    let commands = app.extensions.as_ref().unwrap();
    assert_eq!(commands.generation, generation);
    assert_eq!(
        lock(app.highlights.as_ref().unwrap()).theme(),
        "kage-shadow"
    );
    assert_eq!(
        lock(&app.options).get("theme"),
        Some(&kage_core::options::OptionValue::Str("kage-shadow".into()))
    );

    // The restored attachment still serves gestures.
    type_text(&mut app, "more");
    gesture(&mut app, "<F5>");
    drain(&mut app);
    assert_eq!(
        app.input.text(),
        "keptSummarize keptmoreSummarize keptSummarize keptmore"
    );
}

#[test]
fn an_in_flight_gesture_across_a_staged_reload_never_lands_a_stale_effect() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("config");
    let packages = dir.path().join("packages");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&packages).unwrap();
    let session = SessionId::new();
    let staged = |bindings: &[(&str, &str)], theme: Option<&str>| {
        stage_at(
            &root,
            bindings,
            theme,
            vec![prepared_at(&packages, "alpha")],
        )
        .unwrap()
    };
    let (mut app, _rx) = mounted_over_staged(
        staged(&[("<F5>", "alpha.summarize")], Some("kage-shadow")),
        vec![prepared_at(&packages, "alpha")],
        session,
    );

    // The gesture starts work that pins its generation; the reload at
    // once either lands (the work finished before install) or meets
    // the dispatcher's retiring refusal while the worker still holds
    // the generation.
    type_text(&mut app, "typed");
    gesture(&mut app, "<F5>");
    let changed = staged(
        &[("<F5>", "alpha.summarize"), ("<F6>", "alpha.summarize")],
        Some("kimi-dark"),
    );
    let outcome = app.reload_native_shell(changed);
    drain(&mut app);
    assert_eq!(app.input.text(), "typed");
    let theme = lock(app.highlights.as_ref().unwrap()).theme().to_owned();
    if outcome.is_ok() {
        assert_eq!(theme, "kimi-dark");
    } else {
        assert_eq!(theme, "kage-shadow");
    }

    // Whatever the outcome, the next gesture serves a live generation.
    type_text(&mut app, "after");
    gesture(&mut app, "<F5>");
    drain(&mut app);
    assert_eq!(app.input.text(), "typedafterSummarize typedafter");
}

#[test]
fn an_adopted_session_rebinds_the_scoped_commands() {
    let alpha = program("alpha");
    let shell = shell(&[("<F5>", "alpha.summarize")], &[&alpha]);
    let parent = SessionId::new();
    let child = SessionId::new();
    let (mut app, rx) = mounted_app(shell, vec![alpha], parent);
    type_text(&mut app, "one");
    gesture(&mut app, "<F5>");
    app.session_adopted(child);
    drain(&mut app);
    assert_eq!(app.input.text(), "one");
    assert!(rx_idle(&rx));
    assert!(lock(app.toasts.as_ref().unwrap()).history.is_empty());

    // The new attachment serves the adopted session, and the run
    // state of the session left stays apart.
    gesture(&mut app, "<F5>");
    drain(&mut app);
    assert_eq!(app.input.text(), "oneSummarize one");
    let commands = app.extensions.as_ref().unwrap();
    assert_eq!(commands.session, child);
    assert_eq!(
        commands
            .state
            .entry(&Scope::new("alpha", Profile::ExtensionV1, child, 0, 1))
            .unwrap()
            .runs,
        1
    );
    assert!(
        commands
            .state
            .entry(&Scope::new("alpha", Profile::ExtensionV1, parent, 0, 1))
            .is_none()
    );
}
