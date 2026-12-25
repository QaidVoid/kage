use std::fs;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kage_core::config::composition::Environment;
use kage_core::keymap::{ACTIONS, Lookup, RhsData, parse_key};
use kage_core::sync::lock;
use kage_plugin::typed_input::api::example;
use kage_plugin::typed_input::extension::{ConsentV1, dispatch::Dispatcher, inspect};
use kage_plugin::typed_input::{CommandIds, settings::Roots};
use kage_plugin::{PluginRuntime, SlotItem, SlotName};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::*;
use crate::app::{AppExit, Routed};
use crate::events::shared_buffer;
use crate::keymap::{action, event_from_key};
use crate::theme::{CheckedTheme, Theme};

fn settings(user: &str, project: &str) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("kage.config.stav"), user).unwrap();
    fs::create_dir(root.join(".kage")).unwrap();
    fs::write(root.join(".kage/kage.config.stav"), project).unwrap();
    Roots {
        user: Some(root),
        project: Some(root),
        managed: None,
    }
    .resolve(
        &Environment::default(),
        CommandIds {
            user: &[
                "native.OpenHelp",
                "native.OpenAgents",
                "native.EnterVisual",
                "native.QueuePrompt",
                "native.SteerNow",
                "native.OpenModelPicker",
                "native.unbind",
                "native.nop",
                "native.Missing",
                "alpha.summarize",
            ],
            project: &["native.scroll"],
        },
        &[],
        &[],
    )
    .unwrap()
}

fn program(owner: &str) -> Prepared {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(owner);
    fs::create_dir_all(root.join("modules")).unwrap();
    let mut files = example(false);
    files[3].1 = files[3].1.replace("local-review", owner);
    for (name, source) in files {
        fs::write(root.join(name), source).unwrap();
    }
    let (descriptor, revision) = inspect(&root, owner).unwrap();
    let grants = descriptor.requests.into_iter().collect::<Vec<_>>();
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

fn build(settings: &Settings, packages: &[PackageKeys<'_>]) -> Shell {
    Shell::build(settings, packages, 0, |_| panic!("bundled theme")).unwrap()
}

fn mount(shell: Shell) -> App {
    let (tx, _rx) = mpsc::channel();
    App::from_shell(
        shared_buffer(),
        tx,
        shell,
        kage_plugin::SharedUiState::default(),
    )
}

fn key(text: &str) -> ratatui::crossterm::event::KeyEvent {
    event_from_key(parse_key(text).unwrap())
}

fn exact<'a>(shell: &'a Shell, text: &str) -> &'a Mapping {
    let Lookup::Exact(m) = shell
        .keys()
        .lookup(&Mode::ALL, &parse_keys(text, "\\").unwrap())
    else {
        panic!("missing binding {text}")
    };
    m
}

#[test]
fn all_default_keys_actions_help_and_slots_match_the_embedded_shell() {
    let rt = PluginRuntime::new().unwrap();
    assert!(kage_plugin::load_all(None, &rt).unwrap().all_ok());
    let plan = build(&settings("", ""), &[]);
    assert_eq!(plan.keys().entries().len(), 45);
    assert_eq!(plan.keys().to_data(), lock(&rt.keymap()).to_data());
    for def in ACTIONS {
        assert!(
            action(def.name, def.arg.then_some(-1)).is_some(),
            "{}",
            def.name
        );
    }
    for slot in SlotName::ALL {
        let original = rt.slots().spec(slot).unwrap();
        if slot != SlotName::Start {
            assert_eq!(original, plan.slots.get(slot));
            continue;
        }
        let cards = (0..8)
            .map(|i| defaults::slots(i).get(slot))
            .collect::<Vec<_>>();
        assert!(cards.contains(&original));
        let mut seen = std::collections::BTreeSet::new();
        for card in &cards {
            let (SlotItem::Text(tip), lines) = card.lines.split_last().unwrap() else {
                panic!("missing tip")
            };
            assert_eq!(lines, &original.lines[..original.lines.len() - 1]);
            assert_eq!(tip.hl.as_deref(), Some("KageMuted"));
            assert!(seen.insert(&tip.text));
            assert!(
                include_str!("../../../../kage-plugin/lua/_defaults.lua")
                    .contains(tip.text.strip_prefix("Tip: ").unwrap())
            );
        }
    }
}

#[test]
fn suggestions_are_stable_scoped_and_never_displace_explicit_or_recovery_keys() {
    let cfg = settings(
        r#"keybindings = { bindings = { "<F8>" = "native.OpenHelp", "<F9>" = "native.unbind" } }"#,
        r#"keybindings = { bindings = { "<F7>" = "native.scroll", "<F8>" = "native.scroll" } }"#,
    );
    let alpha = program("alpha");
    let beta = program("beta");
    let mut contributions = [
        PackageKeys {
            program: &beta,
            defaults: &[("<F6>", "summarize"), ("<F10>", "missing")],
        },
        PackageKeys {
            program: &alpha,
            defaults: &[
                ("<F6>", "summarize"),
                ("<F7>", "summarize"),
                ("<F8>", "summarize"),
                ("<F9>", "summarize"),
                ("<C-q>", "summarize"),
                ("<C-p>g", "summarize"),
                ("x", "summarize"),
            ],
        },
    ];
    let first = build(&cfg, &contributions);
    contributions.reverse();
    let second = build(&cfg, &contributions);
    assert_eq!(first.issues(), second.issues());
    assert_eq!(first.keys().to_data(), second.keys().to_data());
    assert!(first.issues().contains(&Issue::Conflict));
    assert!(first.issues().contains(&Issue::Command));
    assert!(first.issues().contains(&Issue::Key));
    for shell in [&first, &second] {
        assert_eq!(exact(shell, "<F6>").owner, "package:alpha");
        assert_eq!(
            exact(shell, "<F6>").rhs,
            Rhs::Extension {
                id: "alpha.summarize".into(),
                revision: alpha.registration().revision
            }
        );
        assert_eq!(exact(shell, "<F7>").owner, PROJECT);
        assert_eq!(exact(shell, "<F7>").rhs, scroll());
        assert_eq!(exact(shell, "<F8>").owner, USER);
        assert_eq!(exact(shell, "<C-p>").owner, "defaults");
        for absent in ["<F9>", "<C-q>", "x"] {
            assert!(matches!(
                shell
                    .keys()
                    .lookup(&Mode::ALL, &[parse_key(absent).unwrap()]),
                Lookup::None
            ));
        }
        let data = shell.keys().to_data();
        assert_eq!(
            data.iter().find(|m| m.lhs == "<F6>").unwrap().rhs,
            RhsData::Nop
        );
    }
    let mut app = mount(first);
    assert_eq!(app.handle_key(key("<C-q>")), Some(AppExit::Quit));
}

#[test]
fn omitted_disabled_or_duplicate_packages_do_not_take_over_defaults() {
    let source =
        r#"keybindings = {bindings = { "<F3>" = "alpha.summarize", "<C-p>" = "native.Missing" }}"#;
    let absent = settings(source, "");
    let disabled = settings(source, r#"plugins = {disabled = ["alpha"]}"#);
    let alpha = program("alpha");
    let package = || PackageKeys {
        program: &alpha,
        defaults: &[("<F8>", "summarize")],
    };
    let baseline = defaults::keys().to_data();
    for plan in [
        build(&absent, &[]),
        build(&disabled, &[package()]),
        build(&absent, &[package(), package()]),
    ] {
        assert!(plan.issues().contains(&Issue::Command));
        assert_eq!(plan.keys().to_data(), baseline);
    }
}

#[test]
fn explicit_unbind_replays_grammar_and_nop_swallows_the_key() {
    let settings = settings(
        r#"keybindings = {bindings = { "x" = "native.nop", "<C-p>" = "native.unbind", "<C-q>" = "native.OpenHelp" }}"#,
        "",
    );
    let shell = build(&settings, &[]);
    assert_eq!(exact(&shell, "x").rhs, Rhs::Nop);
    assert!(matches!(
        shell
            .keys()
            .lookup(&Mode::ALL, &[parse_key("<C-p>").unwrap()]),
        Lookup::None
    ));
    let mut app = mount(shell);
    app.handle_key(key("x"));
    app.handle_key(key("a"));
    assert_eq!(app.input.text(), "a");
    assert_eq!(app.handle_key(key("<C-q>")), None);
    assert!(app.help_overlay.is_some());
    app.handle_key(key("<Esc>"));
    assert!(app.help_overlay.is_none());
}

#[test]
fn typed_leader_timeout_and_explicit_command_identity_survive_sequencing() {
    let settings = settings(
        r#"keybindings = {leader = ",", timeoutlen = 37, bindings = {
        "<leader>" = "native.OpenHelp",
        "<leader>x" = "alpha.summarize"
    }}"#,
        "",
    );
    let alpha = program("alpha");
    let shell = build(
        &settings,
        &[PackageKeys {
            program: &alpha,
            defaults: &[],
        }],
    );
    let mut app = mount(shell);
    let now = Instant::now();
    assert!(app.route_editor_key(key(","), now).is_empty());
    assert_eq!(app.keymap_deadline(), Some(now + Duration::from_millis(37)));
    let fired = app.tick_keymap(now + Duration::from_millis(37));
    app.apply_routed(fired);
    assert!(app.help_overlay.is_some());
    app.handle_key(key("<Esc>"));
    assert!(app.route_editor_key(key(","), now).is_empty());
    let fired = app.route_editor_key(key("x"), now);
    assert_eq!(
        fired,
        [Routed::Extension {
            id: "alpha.summarize".into(),
            revision: alpha.registration().revision
        }]
    );
    assert!(app.input.text().is_empty());
}

#[test]
fn a_retained_theme_and_narrow_frame_remain_available_during_held_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("themes")).unwrap();
    fs::write(
        root.join("themes/ember.theme.stav"),
        r##"groups = { KageMuted = {fg = "#123456"} }"##,
    )
    .unwrap();
    let theme = CheckedTheme::read(root, "ember").unwrap();
    let cfg = settings(r#"ui = {theme = "ember",editor = "vim"}"#, "");
    let alpha = program("alpha");
    let shell = Shell::build(
        &cfg,
        &[PackageKeys {
            program: &alpha,
            defaults: &[],
        }],
        2,
        |name| {
            assert_eq!(name, "ember");
            theme.terminal_groups()
        },
    )
    .unwrap();
    assert_eq!(
        shell.highlights.resolve("KageMuted").fg.as_deref(),
        Some("#123456")
    );
    fs::remove_file(root.join("themes/ember.theme.stav")).unwrap();
    let mut app = mount(shell);
    let mut host = Dispatcher::start().unwrap();
    host.install(vec![alpha]).unwrap();
    let owner = host.bind(kage_core::SessionId::new()).unwrap();
    let request = host.finish(&owner, 1, Instant::now()).unwrap();
    host.wait(Duration::from_secs(5)).unwrap().result.unwrap();
    let (entered, waiting) = mpsc::sync_channel(1);
    let (resume, held) = mpsc::sync_channel(1);
    let handler = std::thread::spawn(move || {
        host.deliver(&request, |_, batch| {
            assert_eq!(batch[0].text, "Finished 1 runs");
            entered.send(()).unwrap();
            held.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .unwrap();
    });
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    for width in [16, 48, 80] {
        let mut terminal = Terminal::new(TestBackend::new(width, 12)).unwrap();
        app.render_into(&mut terminal).unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .any(|cell| !cell.symbol().trim().is_empty())
        );
    }
    app.handle_key(key("a"));
    app.handle_key(key("<Esc>"));
    app.handle_key(key("?"));
    assert!(app.help_overlay.is_some());
    assert_eq!(app.input.text(), "a");
    resume.send(()).unwrap();
    handler.join().unwrap();
    assert_eq!(
        Theme::from_groups(&lock(app.highlights.as_ref().unwrap())).name,
        "ember"
    );
}

#[test]
fn lower_layers_leave_editing_keys_and_recovery_chords_to_the_editor() {
    let cfg = settings(
        "",
        r#"keybindings = { bindings = { "<BS>" = "native.scroll", "<C-a>" = "native.scroll" } }"#,
    );
    let alpha = program("alpha");
    let plan = build(
        &cfg,
        &[PackageKeys {
            program: &alpha,
            defaults: &[
                ("<Left>", "summarize"),
                ("<C-u>", "summarize"),
                ("<Esc>", "summarize"),
                ("<CR>", "summarize"),
                ("<C-c>", "summarize"),
            ],
        }],
    );
    assert_eq!(plan.issues(), &[Issue::Key; 7]);
    let mut app = mount(plan);
    for text in ["a", "b", "<BS>"] {
        app.handle_key(key(text));
    }
    assert_eq!(app.input.text(), "a");
    app.handle_key(key("<C-u>"));
    assert!(app.input.text().is_empty());
}

#[test]
fn a_missed_project_sequence_cannot_replay_a_disabled_submit() {
    let cfg = settings(
        r#"keybindings = {bindings = {"<CR>" = "native.nop"}}"#,
        r#"keybindings = {bindings = {"<F5>x" = "native.scroll"}}"#,
    );
    let (tx, rx) = mpsc::channel();
    let mut app = App::from_shell(
        shared_buffer(),
        tx,
        build(&cfg, &[]),
        kage_plugin::SharedUiState::default(),
    );
    for notation in ["a", "<F5>", "<CR>"] {
        app.handle_key(key(notation));
    }
    assert_eq!(app.input.text(), "a");
    assert!(rx.try_recv().is_err());
}

#[test]
fn start_card_prefers_the_explicit_user_shortcut_to_the_default() {
    let cfg = settings(
        r#"keybindings = { bindings = { "<M-m>" = "native.OpenModelPicker" } }"#,
        "",
    );
    let mut app = mount(build(&cfg, &[]));
    assert_eq!(app.key_label("OpenModelPicker").as_deref(), Some("alt+m"));
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let body = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    assert!(body.contains("alt+m to change"));
}

#[test]
fn keybindings_help_identifies_the_authorized_source_for_each_shell() {
    let (tx, _) = mpsc::channel();
    let legacy = App::new(shared_buffer(), tx);
    let native = mount(build(&settings("", ""), &[]));
    for (mut app, is_native) in [(legacy, false), (native, true)] {
        app.push_keybindings();
        let buffer = lock(&app.buffer);
        let Some(crate::buffer::Block::Custom { text, .. }) =
            buffer.blocks().last().map(Arc::as_ref)
        else {
            panic!("expected keybinding help");
        };
        assert_eq!(text.contains("only kage.config.stav"), is_native);
        assert_eq!(text.contains("init.lua or config.toml"), !is_native);
    }
}

#[test]
fn an_incomplete_authored_sequence_respects_a_disabled_submit() {
    let cfg = settings(
        r#"keybindings = {bindings = {"<CR>" = "native.nop", "<F5>x" = "native.OpenHelp"}}"#,
        "",
    );
    let (tx, rx) = mpsc::channel();
    let mut app = App::from_shell(
        shared_buffer(),
        tx,
        build(&cfg, &[]),
        kage_plugin::SharedUiState::default(),
    );
    for notation in ["a", "<F5>", "<CR>"] {
        app.handle_key(key(notation));
    }
    assert_eq!(app.input.text(), "a");
    assert!(rx.try_recv().is_err());
}

fn normal_with(bindings: &str, text: &str) -> App {
    let cfg = settings(
        &format!("ui = {{editor = \"vim\"}}\nkeybindings = {{bindings = {{ {bindings} }} }}"),
        "",
    );
    let mut app = mount(build(&cfg, &[]));
    app.input.paste(text);
    app.handle_key(key("<Esc>"));
    app.handle_key(key("0"));
    app
}

#[test]
fn replayed_operators_finish_their_motion_before_another_mapping() {
    let mut app = normal_with(r#""dx" = "native.OpenHelp", "w" = "native.nop""#, "one two");
    for k in ["d", "w"] {
        app.handle_key(key(k));
    }
    assert_eq!(app.input.text(), "two");
    assert!(!app.input.is_pending());
}

#[test]
fn a_disabled_continuation_does_not_leave_an_armed_prefix() {
    let mut app = normal_with(r#""x" = "native.nop""#, "abc");
    for k in ["z", "x", "x"] {
        app.handle_key(key(k));
    }
    assert_eq!(app.input.text(), "abc");
    assert!(!app.input.is_pending());
}

#[test]
fn hints_do_not_advertise_sequences_that_start_with_an_unmapped_hatch() {
    for start in ["<C-q>", "<C-c>", "<C-g>"] {
        let cfg = settings(
            &format!(
                "keybindings = {{bindings = {{ \"{start}m\" = \"native.OpenModelPicker\" }} }}"
            ),
            "",
        );
        let plan = build(&cfg, &[]);
        assert_eq!(plan.issues(), &[Issue::Key]);
        let mut app = mount(plan);
        assert_eq!(app.key_label("OpenModelPicker").as_deref(), Some("ctrl+p"));
    }
}

#[test]
fn an_expired_prefix_does_not_restore_a_disabled_normal_key() {
    let mut app = normal_with(r#""x" = "native.nop""#, "abc");
    let now = Instant::now();
    assert!(app.route_editor_key(key("z"), now).is_empty());
    let steps = app.tick_keymap(now + Duration::from_secs(2));
    app.apply_routed(steps);
    for _ in 0..2 {
        app.handle_key(key("x"));
    }
    assert_eq!(app.input.text(), "abc");
    assert!(!app.input.is_pending());
}

#[test]
fn missed_prefix_respects_authored_actions() {
    for delay in [Duration::ZERO, Duration::from_secs(2)] {
        for k in ["x", "<C-c>"] {
            let mut app = normal_with(&format!(r#""{k}" = "native.OpenHelp""#), "abc");
            let now = Instant::now();
            assert!(app.route_editor_key(key("z"), now).is_empty());
            if !delay.is_zero() {
                let steps = app.tick_keymap(now + delay);
                app.apply_routed(steps);
            }
            app.handle_key(key(k));
            assert_eq!(app.input.text(), "abc");
            assert!(app.help_overlay.is_some());
            assert!(!app.input.is_pending());
        }
    }
}

#[test]
fn package_named_defaults_has_distinct_provenance() {
    let program = program("defaults");
    let shell = build(
        &settings("", ""),
        &[PackageKeys {
            program: &program,
            defaults: &[("<F6>", "summarize")],
        }],
    );
    assert_eq!(exact(&shell, "<F6>").owner, "package:defaults");
}

#[test]
fn a_recovered_help_mapping_opens_before_enter_can_submit() {
    for bindings in [
        r#""<F5><F6>x" = "native.nop", "<F6>" = "native.OpenHelp""#,
        r#""<F5>x" = "native.nop", "<F5>" = "native.OpenHelp""#,
    ] {
        let cfg = settings(
            &format!("keybindings = {{bindings = {{ {bindings} }} }}"),
            "",
        );
        let (tx, rx) = mpsc::channel();
        let mut app = App::from_shell(
            shared_buffer(),
            tx,
            build(&cfg, &[]),
            kage_plugin::SharedUiState::default(),
        );
        app.handle_key(key("a"));
        app.handle_key(key("<F5>"));
        if bindings.contains("<F6>") {
            app.handle_key(key("<F6>"));
        }
        app.handle_key(key("<CR>"));
        assert_eq!(app.input.text(), "a");
        assert!(rx.try_recv().is_err());
        assert!(app.help_overlay.is_none());
    }
}

#[test]
fn a_recovered_prefix_waits_for_the_longer_mapping_or_timeout() {
    let cfg = settings(
        r#"keybindings = {bindings = {
        "<F5>x" = "native.nop",
        "<F6>" = "native.OpenHelp",
        "<F6>m" = "native.nop"
    }}"#,
        "",
    );
    let mut app = mount(build(&cfg, &[]));
    for k in ["<F5>", "<F6>", "m", "<F5>", "<F6>"] {
        app.handle_key(key(k));
        assert!(app.help_overlay.is_none());
    }
    assert!(app.input.text().is_empty());
    app.expire_keymap(Instant::now() + Duration::from_secs(2));
    assert!(app.help_overlay.is_some());
}

#[test]
fn expired_suffixes_do_not_mix_with_later_input() {
    for (prefix, next) in [("ab", "x"), ("aa", "ab")] {
        let cfg = settings(
            r#"keybindings = {bindings = {
            "abc" = "native.nop", "bx" = "native.OpenHelp", "aab" = "native.OpenHelp"
        }}"#,
            "",
        );
        let mut app = mount(build(&cfg, &[]));
        for k in prefix.chars() {
            app.handle_key(key(&k.to_string()));
        }
        let deadline = app.keymap_deadline().unwrap();
        app.expire_keymap(deadline);
        assert_eq!(app.input.text(), prefix);
        assert!(app.keymap_deadline().is_none());
        for k in next.chars() {
            app.handle_key(key(&k.to_string()));
        }
        if let Some(deadline) = app.keymap_deadline() {
            app.expire_keymap(deadline);
        }
        assert!(app.help_overlay.is_none());
        assert_eq!(app.input.text(), format!("{prefix}{next}"));
    }
}

#[test]
fn queued_keys_cannot_cross_from_an_agent_to_the_parent_draft() {
    for keys in [&["<F5>", "<Esc>", "<CR>"][..], &["<CR>", "<C-c>"]] {
        let cfg = settings(
            r#"keybindings = {bindings = {
            "<F5><Esc><CR>x" = "native.nop", "<CR>x" = "native.nop"
        }}"#,
            "",
        );
        let (tx, rx) = mpsc::channel();
        let mut app = App::from_shell(
            shared_buffer(),
            tx,
            build(&cfg, &[]),
            kage_plugin::SharedUiState::default(),
        );
        app.input.paste("private main draft");
        let child = kage_core::SessionId::new();
        app.agent_buffers.insert(child, shared_buffer());
        app.set_focus(Some(child));
        assert!(app.focused_read_only());
        for k in keys {
            app.handle_key(key(k));
        }
        app.expire_keymap(Instant::now() + Duration::from_secs(2));
        assert!(app.focus.is_none());
        assert_eq!(app.input.text(), "private main draft");
        assert!(rx.try_recv().is_err());
        assert!(app.keymap_deadline().is_none());
    }
}

#[test]
fn expired_keys_refresh_command_completion_before_enter() {
    let mut ordinary = mount(build(&settings("", ""), &[]));
    ordinary.handle_key(key("/"));
    ordinary.handle_key(key("<CR>"));
    assert!(!ordinary.input.text().is_empty());
    let mut app = mount(build(
        &settings(
            r#"keybindings = {bindings = {"/<CR>x" = "native.nop"}}"#,
            "",
        ),
        &[],
    ));
    app.handle_key(key("/"));
    app.handle_key(key("<CR>"));
    app.expire_keymap(app.keymap_deadline().unwrap());
    assert_eq!(app.input.text(), ordinary.input.text());
}

#[test]
fn a_completion_cannot_overtake_a_buffered_character() {
    let mut app = mount(build(
        &settings(r#"keybindings = {bindings = {"dd" = "native.nop"}}"#, ""),
        &[],
    ));
    for k in ["/", "m", "o", "d", "<CR>"] {
        app.handle_key(key(k));
    }
    app.expire_keymap(Instant::now() + Duration::from_secs(2));
    assert_eq!(app.input.text().trim(), "/model");
}

#[test]
fn adopting_a_new_session_discards_pending_shortcuts() {
    let cfg = settings(r#"keybindings = {bindings = {"<CR>x" = "native.nop"}}"#, "");
    let mut app = mount(build(&cfg, &[]));
    app.input.paste("work in progress");
    app.handle_key(key("<CR>"));
    let deadline = app.keymap_deadline().unwrap();
    app.session_adopted(kage_core::SessionId::new());
    app.expire_keymap(deadline);
    assert_eq!(app.input.text(), "work in progress");
    assert!(app.keymap_deadline().is_none());
}

#[test]
fn an_earlier_enter_cannot_send_a_later_paste() {
    let cfg = settings(r#"keybindings = {bindings = {"<CR>x" = "native.nop"}}"#, "");
    let (tx, rx) = mpsc::channel();
    let mut app = App::from_shell(
        shared_buffer(),
        tx,
        build(&cfg, &[]),
        kage_plugin::SharedUiState::default(),
    );
    app.handle_key(key("<CR>"));
    let deadline = app.keymap_deadline().unwrap();
    app.handle_paste("draft");
    app.expire_keymap(deadline);
    assert_eq!(app.input.text(), "draft");
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_dismissed_completion_stays_closed_after_timeout() {
    let cfg = settings(
        r#"keybindings = {bindings = {"/<Esc>x" = "native.nop"}}"#,
        "",
    );
    let mut app = mount(build(&cfg, &[]));
    for k in ["/", "<Esc>"] {
        app.handle_key(key(k));
    }
    app.expire_keymap(app.keymap_deadline().unwrap());
    assert!(app.input_completion.is_none());
}

#[test]
fn an_async_recall_invalidates_pending_submit() {
    let cfg = settings(r#"keybindings = {bindings = {"<CR>x" = "native.nop"}}"#, "");
    let mut app = mount(build(&cfg, &[]));
    app.handle_key(key("<CR>"));
    let deadline = app.keymap_deadline().unwrap();
    app.restore_prompt_into_draft(
        None,
        vec![kage_core::Content::Text {
            text: "recalled".into(),
        }],
    );
    app.expire_keymap(deadline);
    assert_eq!(app.input.text(), "recalled");
}

#[test]
fn a_pending_literal_precedes_a_paste_or_external_edit() {
    let cfg = settings(r#"keybindings = {bindings = {"dd" = "native.nop"}}"#, "");
    let mut app = mount(build(&cfg, &[]));
    app.handle_key(key("d"));
    app.handle_paste("raft");
    assert_eq!(app.input.text(), "draft");
    app.handle_key(key("d"));
    assert!(app.external_edit_key(key("<C-g>")));
    assert!(app.before_edit().is_none());
    assert_eq!(app.input.text(), "draftd");
}

#[test]
fn a_modal_interruption_cancels_borrowed_editor_input() {
    let cfg = settings(r#"keybindings = {bindings = {"<CR>x" = "native.nop"}}"#, "");
    let mut app = mount(build(&cfg, &[]));
    app.input.paste("unfinished");
    app.handle_key(key("<CR>"));
    let deadline = app.keymap_deadline().unwrap();
    app.open_help();
    app.handle_key(key("<Esc>"));
    assert!(app.help_overlay.is_none());
    app.expire_keymap(deadline);
    assert_eq!(app.input.text(), "unfinished");
}

#[test]
fn replacing_a_draft_invalidates_slash_completion() {
    let cfg = settings(r#"keybindings = {bindings = {"/x" = "native.nop"}}"#, "");
    for recall in [true, false] {
        let (tx, rx) = mpsc::channel();
        let mut app = App::from_shell(
            shared_buffer(),
            tx,
            build(&cfg, &[]),
            kage_plugin::SharedUiState::default(),
        );
        app.handle_key(key("/"));
        app.before_edit();
        assert!(app.input_completion.is_some());
        if recall {
            app.restore_prompt_into_draft(
                None,
                vec![kage_core::Content::Text {
                    text: "recalled".into(),
                }],
            );
        } else {
            app.replace_from_editor("draft\n");
        }
        assert!(app.input_completion.is_none());
        app.handle_key(key("<CR>"));
        let expected = if recall { "recalled\n\n/" } else { "draft" };
        assert!(matches!(rx.try_recv(), Ok(RunRequest::Submit {text, ..}) if text == expected));
    }
}

#[test]
fn external_replacement_retires_visual_anchors_and_pending_operators() {
    for prefix in ["v", "d", "r"] {
        let mut app = normal_with(&format!(r#""{prefix}x" = "native.nop""#), "abcd");
        for k in ["l", "l", prefix] {
            app.handle_key(key(k));
        }
        app.before_edit();
        app.replace_from_editor("x");
        assert_eq!(app.input.input_visual_range(), None);
        let mut terminal = Terminal::new(TestBackend::new(48, 12)).unwrap();
        app.render_into(&mut terminal).unwrap();
        assert!(!app.input.is_pending());
        app.handle_key(key("w"));
        assert_eq!(app.input.text(), "x");
    }
}

#[test]
fn mapped_submit_retires_visual_anchors_before_redraw() {
    for action in ["QueuePrompt", "SteerNow"] {
        let cfg = settings(
            &format!(
                r#"ui = {{editor = "vim"}}
keybindings = {{bindings = {{"<F6>" = "native.{action}"}}}}"#
            ),
            "",
        );
        let (tx, rx) = mpsc::channel();
        let mut app = App::from_shell(
            shared_buffer(),
            tx,
            build(&cfg, &[]),
            kage_plugin::SharedUiState::default(),
        );
        let usage = crate::usage::shared_session_usage();
        lock(&usage).working = true;
        app.set_session_usage(usage);
        app.input.paste("abcd");
        for k in ["<Esc>", "0", "l", "l", "v"] {
            app.handle_key(key(k));
        }
        assert!(app.input.input_visual_range().is_some());
        app.handle_key(key("<F6>"));
        assert!(rx.try_recv().is_ok());
        assert!(app.input.text().is_empty());
        assert_eq!(app.input.input_visual_range(), None);
        let mut terminal = Terminal::new(TestBackend::new(48, 12)).unwrap();
        app.render_into(&mut terminal).unwrap();
    }
}

#[test]
fn conversation_visual_shortcuts_cannot_disable_modeless_paste() {
    let cfg = settings(
        r#"keybindings = {bindings = {"<F6>" = "native.EnterVisual"}}"#,
        "",
    );
    let mut app = mount(build(&cfg, &[]));
    app.handle_key(key("<F6>"));
    app.handle_paste("draft");
    assert_eq!(app.input.text(), "draft");
    assert!(app.screen_selection.is_none());
}

#[test]
fn a_draft_attachment_preserves_conversation_visual_navigation() {
    let mut app = normal_with("", "abcd");
    for k in ["<C-w>", "v"] {
        app.handle_key(key(k));
    }
    let before = app.screen_selection.unwrap();
    app.input.attach_image(crate::image::AttachedImage {
        source: kage_core::MediaSource::Base64 {
            data: "AAAA".into(),
        },
        mime: "image/png".into(),
        label: "sample".into(),
        bytes: 3,
    });
    app.handle_key(key("j"));
    assert_ne!(app.screen_selection.unwrap().1, before.1);
}

#[test]
fn a_synchronous_attachment_invalidates_an_old_command_completion() {
    let mut app = mount(build(&settings("", ""), &[]));
    for k in ["/", "m", "o", "d"] {
        app.handle_key(key(k));
    }
    assert!(app.input_completion.is_some());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.png");
    fs::write(&path, [0x89, b'P', b'N', b'G', 13, 10, 26, 10, 1]).unwrap();
    app.attach_image_path(path.to_str());
    assert_eq!(app.input.attached().len(), 1);
    let attached = app.input.text().to_owned();
    app.handle_key(key("<Tab>"));
    assert_eq!(app.input.text(), attached);
}

#[test]
fn an_editor_preview_keeps_the_unsent_history_stash() {
    let mut app = mount(build(&settings("", ""), &[]));
    app.input.set_history(vec!["previous".into()]);
    app.input.paste("unsent");
    app.handle_key(key("<Up>"));
    assert_eq!(app.input.text(), "previous");
    app.set_editor_modeless(false);
    app.set_editor_modeless(true);
    app.handle_key(key("<Down>"));
    assert_eq!(app.input.text(), "unsent");
}

#[test]
fn attachment_during_replay_keeps_following_input() {
    let cfg = settings(r#"keybindings = {bindings = {"<CR>x" = "native.nop"}}"#, "");
    let mut app = mount(build(&cfg, &[]));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.png");
    fs::write(&path, [0x89, b'P', b'N', b'G', 13, 10, 26, 10, 1]).unwrap();
    app.input.paste(&format!("/attach {}", path.display()));
    app.handle_key(key("<CR>"));
    app.handle_key(key("a"));
    assert_eq!(app.input.attached().len(), 1);
    assert!(app.input.text().ends_with('a'));
}

#[test]
fn shifted_shortcuts_take_the_same_route_for_both_terminal_encodings() {
    use ratatui::crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers};
    for c in ['q', 'c', 'g'] {
        let cfg = settings(
            &format!(r#"keybindings = {{bindings = {{"<C-S-{c}>m" = "native.OpenHelp"}}}}"#),
            "",
        );
        for letter in [c, c.to_ascii_uppercase()] {
            let mut app = mount(build(&cfg, &[]));
            let event = KeyEvent::new(
                Code::Char(letter),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            );
            assert!(!app.external_edit_key(event));
            assert!(app.handle_key(event).is_none());
            app.handle_key(key("m"));
            assert!(app.help_overlay.is_some());
        }
    }
}

#[test]
fn switching_editor_style_cancels_a_pending_enter() {
    for live in [false, true] {
        let (mut app, rx) = normal_connected(r#""<CR>x" = "native.nop""#);
        app.handle_key(key("<CR>"));
        let deadline = app.keymap_deadline().unwrap();
        if live {
            app.apply_option(
                "editor",
                &kage_core::options::OptionValue::Str("modeless".into()),
                false,
            );
        } else {
            app.set_editor_modeless(true);
        }
        app.expire_keymap(deadline);
        assert_eq!(app.input.text(), "draft");
        assert!(app.keymap_deadline().is_none());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn mouse_focus_changes_cannot_replay_visual_input_as_a_submit() {
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let (mut app, rx) = normal_connected(r#""i<CR>x" = "native.nop""#);
    let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
    app.render_into(&mut terminal).unwrap();
    for k in ["v", "i", "<CR>"] {
        app.handle_key(key(k));
    }
    let deadline = app.keymap_deadline().unwrap();
    let row = lock(&app.buffer).last_area_y();
    app.handle_mouse_event(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row,
        modifiers: KeyModifiers::NONE,
    });
    app.expire_keymap(deadline);
    assert_eq!(app.input.text(), "draft");
    assert!(app.keymap_deadline().is_none());
    assert!(rx.try_recv().is_err());
}

fn normal_connected(bindings: &str) -> (App, mpsc::Receiver<RunRequest>) {
    let cfg = settings(
        &format!(
            r#"ui = {{editor = "vim"}}
keybindings = {{bindings = {{ {bindings} }} }}"#
        ),
        "",
    );
    let (tx, rx) = mpsc::channel();
    let mut app = App::from_shell(
        shared_buffer(),
        tx,
        build(&cfg, &[]),
        kage_plugin::SharedUiState::default(),
    );
    app.input.paste("draft");
    app.handle_key(key("<Esc>"));
    app.handle_key(key("0"));
    (app, rx)
}

#[test]
fn a_missed_shifted_control_chord_cannot_delete_the_draft() {
    use ratatui::crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers};
    for letter in ['c', 'C'] {
        for missed in [true, false] {
            let (mut app, _rx) = normal_connected("");
            if missed {
                app.handle_key(key("z"));
            }
            app.handle_key(KeyEvent::new(
                Code::Char(letter),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ));
            assert_eq!(app.input.text(), "draft");
        }
    }
}

#[test]
fn native_settings_require_a_managed_host() {
    let mut app = mount(build(&settings("", ""), &[]));
    app.open_settings();
    assert!(app.settings_overlay.is_none());
}

#[test]
fn background_recall_preserves_the_active_visual_selection() {
    let (mut app, rx) = normal_connected(r#""i<CR>x" = "native.nop""#);
    for k in ["v", "i", "<CR>"] {
        app.handle_key(key(k));
    }
    let deadline = app.keymap_deadline().unwrap();
    app.restore_prompt_into_draft(
        Some(kage_core::SessionId::new()),
        vec![kage_core::Content::Text {
            text: "other".into(),
        }],
    );
    app.expire_keymap(deadline);
    assert_eq!(app.input.text(), "draft");
    assert!(rx.try_recv().is_err());
    assert!(app.input.input_visual_range().is_some());
}

#[test]
fn a_mouse_pane_change_cancels_draft_operators() {
    let (mut app, _rx) = normal_connected("");
    let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let y = lock(&app.buffer).last_area_y();
    app.handle_key(key("d"));
    app.mouse_down(y, 1);
    app.handle_key(key("G"));
    assert_eq!(app.input.text(), "draft");
}

#[test]
fn a_dismissed_context_menu_does_not_revive_submit() {
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let cfg = settings(r#"keybindings = {bindings = {"<CR>x" = "native.nop"}}"#, "");
    let (tx, rx) = mpsc::channel();
    let mut app = App::from_shell(
        shared_buffer(),
        tx,
        build(&cfg, &[]),
        kage_plugin::SharedUiState::default(),
    );
    {
        let mut buf = lock(&app.buffer);
        buf.append_assistant_delta("visible");
        buf.finish_streaming();
    }
    let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let y = lock(&app.buffer).last_area_y();
    app.input.paste("draft");
    app.handle_key(key("<CR>"));
    let deadline = app.keymap_deadline().unwrap();
    let mut mouse = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: 1,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse_event(mouse);
    assert!(app.context_menu.is_some());
    mouse.kind = MouseEventKind::ScrollUp;
    app.handle_mouse_event(mouse);
    assert!(app.context_menu.is_none());
    app.expire_keymap(deadline);
    assert_eq!(app.input.text(), "draft");
    assert!(rx.try_recv().is_err());
}

#[test]
fn native_theme_commands_never_leave_the_option_ahead_of_the_palette() {
    let mut app = mount(build(&settings(r#"ui = {theme = "kage-shadow"}"#, ""), &[]));
    app.run_theme_command("set kage-dawn");
    app.apply_option_changes();
    app.refresh_highlights();
    let name = lock(app.highlights.as_ref().unwrap()).theme().to_owned();
    assert_eq!(
        lock(&app.options).get("theme"),
        Some(&kage_core::options::OptionValue::Str(name))
    );
}

#[test]
fn read_only_keys_do_not_target_the_next_run() {
    use kage_core::protocol::{Envelope, HostEvent, RunOutcome};
    use kage_core::{SessionId, ToolCallId};
    let cfg = settings(r#"keybindings = {bindings = {"<CR>x" = "native.nop"}}"#, "");
    let (tx, rx) = mpsc::channel();
    let mut app = App::from_shell(
        shared_buffer(),
        tx,
        build(&cfg, &[]),
        kage_plugin::SharedUiState::default(),
    );
    let parent = SessionId::new();
    let child = SessionId::new();
    app.active_session = Some(parent);
    let event = |seq, host: HostEvent| Envelope {
        session: child,
        seq,
        event: host.into(),
    };
    app.apply_envelope(event(
        1,
        HostEvent::AgentSpawned {
            parent,
            tool_call_id: ToolCallId::new("a"),
            agent: "explore".into(),
            description: "task".into(),
            swarm: None,
            background: false,
        },
    ));
    app.apply_envelope(event(2, HostEvent::RunStarted));
    app.focus_agent(child);
    assert_eq!(app.focus, Some(child));
    app.input.paste("hidden");
    app.apply_envelope(event(
        3,
        HostEvent::RunEnded {
            outcome: RunOutcome::Completed,
        },
    ));
    assert!(app.focused_read_only());
    app.handle_key(key("<CR>"));
    let deadline = app.keymap_deadline().unwrap();
    app.apply_envelope(event(4, HostEvent::RunStarted));
    assert!(!app.focused_read_only());
    app.expire_keymap(deadline);
    assert_eq!(app.input.text(), "hidden");
    assert!(rx.try_recv().is_err());
}

#[test]
fn modified_recovery_chords_cannot_complete_a_change_operator() {
    for bindings in [
        r#""<C-c>" = "native.nop""#,
        r#""<C-c>" = "native.nop", "cx" = "native.nop""#,
    ] {
        let (mut app, _rx) = normal_connected(bindings);
        app.handle_key(key("c"));
        app.handle_key(key("<C-c>"));
        assert_eq!(app.input.text(), "draft");
        assert!(!app.input.is_pending());
    }
}

#[test]
fn adopting_a_session_discards_a_vim_count() {
    let (mut app, _rx) = normal_connected("");
    app.handle_key(key("3"));
    app.session_adopted(kage_core::SessionId::new());
    app.handle_key(key("x"));
    assert_eq!(app.input.text(), "raft");
}

#[test]
fn a_recovery_mapping_interrupts_an_operator_and_opens_its_target() {
    let (mut app, _rx) = normal_connected(r#""cx" = "native.nop", "<C-c>" = "native.OpenHelp""#);
    app.handle_key(key("c"));
    app.handle_key(key("<C-c>"));
    assert!(app.help_overlay.is_some());
    assert_eq!(app.input.text(), "draft");
}

#[test]
fn recovery_clears_a_numeric_prefix() {
    let (mut app, _rx) = normal_connected("");
    for k in ["3", "<C-c>", "x"] {
        app.handle_key(key(k));
    }
    assert_eq!(app.input.text(), "raft");
}

#[test]
fn unrepresentable_modifiers_cannot_be_treated_as_plain_operator_keys() {
    use ratatui::crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers};
    for modifiers in [KeyModifiers::META, KeyModifiers::HYPER] {
        for bindings in ["", r#""dx" = "native.nop""#] {
            let (mut app, _rx) = normal_connected(bindings);
            app.handle_key(key("d"));
            app.handle_key(KeyEvent::new(Code::Char('d'), modifiers));
            assert_eq!(app.input.text(), "draft");
            assert!(app.keymap_deadline().is_none());
            assert!(!app.input.is_pending());
        }
    }
}

#[test]
fn shifted_grammar_letters_resolve_identically_after_a_miss() {
    use ratatui::crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers};
    for prefix in [false, true] {
        let (mut app, _rx) = normal_connected("");
        if prefix {
            app.handle_key(key("z"));
        }
        app.handle_key(KeyEvent::new(Code::Char('x'), KeyModifiers::SHIFT));
        assert_eq!(app.input.text(), "draft");
    }
}

#[test]
fn an_aborted_external_edit_cannot_leave_an_operator_armed() {
    let mut app = normal_with(r#""dx" = "native.nop""#, "one two");
    app.handle_key(key("d"));
    app.before_edit();
    app.handle_key(key("w"));
    assert_eq!(app.input.text(), "one two");
}

#[test]
fn changing_panes_in_insert_mode_drops_the_previous_sequence() {
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let (mut app, rx) = normal_connected(r#""<Esc>I<CR>x" = "native.nop""#);
    app.handle_key(key("i"));
    let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
    app.render_into(&mut terminal).unwrap();
    let row = lock(&app.buffer).last_area_y();
    let mut mouse = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse_event(mouse);
    for k in ["<Esc>", "I", "<CR>"] {
        app.handle_key(key(k));
    }
    let deadline = app.keymap_deadline().unwrap();
    mouse.row = 17;
    app.handle_mouse_event(mouse);
    app.expire_keymap(deadline);
    assert_eq!(app.input.text(), "draft");
    assert!(rx.try_recv().is_err());
}

#[test]
fn only_a_press_can_answer_a_native_approval() {
    use kage_core::protocol::{Envelope, HostEvent, PermissionGrant, RequestId};
    use ratatui::crossterm::event::KeyEventKind;
    let (mut app, rx) = normal_connected("");
    let input = serde_json::json!({"command":"ls"});
    app.apply_envelope(Envelope {
        session: kage_core::SessionId::new(),
        seq: 1,
        event: HostEvent::PermissionRequested {
            request_id: RequestId(1),
            tool_call_id: None,
            tool: "shell".into(),
            subject: "ls".into(),
            input: input.clone(),
            grant: PermissionGrant::Tool,
        }
        .into(),
    });
    assert!(app.drain_engine_events());
    app.approval_panel = Some(crate::overlay::ApprovalPanel::new(
        "shell",
        &input,
        None,
        Instant::now()
            .checked_sub(crate::overlay::approval::TYPE_AHEAD_GUARD)
            .unwrap(),
    ));
    for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
        for letter in ["a", "y"] {
            let mut event = key(letter);
            event.kind = kind;
            app.handle_key(event);
            assert!(rx.try_recv().is_err());
            assert!(app.approval_panel.is_some());
        }
    }
    app.handle_key(key("y"));
    assert!(matches!(
        rx.try_recv(),
        Ok(RunRequest::ResolvePermission {
            request_id: RequestId(1),
            ..
        })
    ));
    assert!(app.approval_panel.is_none());
}

/// A native shell app pointed at a checked theme directory beside
/// `config/themes`.
fn theme_app(user: &str) -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = mount(build(&settings(user, ""), &[]));
    app.set_themes_dir(dir.path().join("themes"));
    (dir, app)
}

fn write_theme(dir: &tempfile::TempDir, name: &str, body: &str) {
    let themes = dir.path().join("themes");
    fs::create_dir_all(&themes).unwrap();
    fs::write(themes.join(format!("{name}.theme.stav")), body).unwrap();
}

#[test]
fn a_live_theme_switch_swaps_the_palette_and_records_the_option() {
    let (dir, mut app) = theme_app("ui = {theme = \"kage-shadow\"}");
    write_theme(&dir, "ember", "groups = { KageMuted = {fg = \"#123456\"} }");
    app.run_theme_command("set ember");
    let highlights = lock(app.highlights.as_ref().unwrap());
    assert_eq!(highlights.theme(), "ember");
    assert_eq!(
        highlights.resolve("KageMuted").fg.as_deref(),
        Some("#123456")
    );
    drop(highlights);
    assert_eq!(
        lock(&app.options).get("theme"),
        Some(&kage_core::options::OptionValue::Str("ember".into()))
    );
    // The switched name is listed by the completion cache.
    assert!(app.theme_names().contains(&"ember".to_owned()));
}

#[test]
fn a_failed_theme_check_keeps_the_highlights_and_explains() {
    let (dir, mut app) = theme_app("ui = {theme = \"kage-shadow\"}");
    let before = serde_json::to_value(lock(app.highlights.as_ref().unwrap()).clone()).unwrap();
    write_theme(&dir, "ember", "groups = 5");
    app.run_theme_command("set ember");
    let after = serde_json::to_value(lock(app.highlights.as_ref().unwrap()).clone()).unwrap();
    assert_eq!(before, after, "a failed check leaves the palette untouched");
    assert_eq!(
        lock(&app.options).get("theme"),
        Some(&kage_core::options::OptionValue::Str("kage-shadow".into()))
    );
    let notifications = lock(app.toasts.as_ref().unwrap());
    assert!(!notifications.history.is_empty());
    assert!(
        notifications.history.back().unwrap().text.contains("ember"),
        "{}",
        notifications.history.back().unwrap().text
    );
}

#[test]
fn a_live_theme_switch_keeps_the_draft_cursor_scroll_and_approval() {
    let (dir, mut app) = theme_app("ui = {theme = \"kage-shadow\"}");
    write_theme(&dir, "ember", "groups = { KageMuted = {fg = \"#123456\"} }");
    app.input.paste("drafted");
    for _ in 0..3 {
        app.handle_key(key("<Left>"));
    }
    let cursor = app.input.cursor();
    let text = app.input.text().to_owned();
    app.set_scroll(3);
    let scroll = lock(&app.buffer).scroll();
    app.approval_panel = Some(crate::overlay::ApprovalPanel::new(
        "shell",
        &serde_json::json!({"command":"ls"}),
        None,
        Instant::now(),
    ));

    app.run_theme_command("set ember");

    assert_eq!(lock(app.highlights.as_ref().unwrap()).theme(), "ember");
    assert_eq!(app.input.text(), text);
    assert_eq!(app.input.cursor(), cursor);
    assert_eq!(lock(&app.buffer).scroll(), scroll);
    assert!(app.approval_panel.is_some());
}
