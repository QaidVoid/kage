//! The wiring between the vim state machine and the shell's shared state.
//!
//! Each test drives the pure half: the key state machine's outcomes, the
//! fold and focus mapping, the command mapping and the folder path helper.
//! None of them builds a window.

use kage_desktop::ui::bridge::{ShellRequest, shell_request};
use kage_desktop::ui::detail::FoldState;
use kage_desktop::ui::overlays::{VIM_COMMANDS, help_lines, join_folder};
use kage_desktop::ui::vim::{
    self, FocusRequest, FoldAction, Outcome, Vim, focus_request, fold_action,
};
use smudge::core::input::{Key, KeyEvent, Modifiers};

/// A pressed key for `text`, with no modifiers.
fn key(text: &str) -> KeyEvent {
    KeyEvent {
        key: Key::Character(text.to_owned()),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text: None,
    }
}

/// A pressed key for `text` with Control held.
fn control(text: &str) -> KeyEvent {
    KeyEvent {
        key: Key::Character(text.to_owned()),
        pressed: true,
        repeat: false,
        modifiers: Modifiers {
            control: true,
            ..Modifiers::default()
        },
        text: None,
    }
}

/// The cursor row the first outcome of `keys` reports, when any is a
/// cursor move.
fn cursor_after(vim: &mut Vim, keys: &[&str], total: usize) -> Option<Option<usize>> {
    keys.iter()
        .filter_map(|text| vim.handle(&key(text), total))
        .filter_map(|outcome| match outcome {
            Outcome::Cursor(row) => Some(row),
            _ => None,
        })
        .last()
}

#[test]
fn cursor_outcomes_move_through_the_rows() {
    let mut vim = Vim::new();
    assert_eq!(
        cursor_after(&mut vim, &["j"], 10),
        Some(Some(0)),
        "the first j lands on the top row"
    );
    assert_eq!(
        cursor_after(&mut vim, &["j"], 10),
        Some(Some(1)),
        "a second j steps down one row"
    );
    assert_eq!(
        cursor_after(&mut vim, &["k"], 10),
        Some(Some(0)),
        "k steps back up one row"
    );
    assert_eq!(
        cursor_after(&mut vim, &["j", "G"], 10),
        Some(Some(9)),
        "G lands on the last row"
    );
    assert_eq!(
        cursor_after(&mut vim, &["k", "g", "g"], 10),
        Some(Some(0)),
        "gg returns to the first row"
    );
    let mut paged = Vim::new();
    assert_eq!(
        paged.handle(&key("j"), 100),
        Some(Outcome::Cursor(Some(0))),
        "j puts the cursor on the top row"
    );
    assert_eq!(
        paged.handle(&control("d"), 100),
        Some(Outcome::Cursor(Some(vim::PAGE))),
        "Ctrl D moves down one page"
    );
    assert_eq!(
        paged.handle(&control("u"), 100),
        Some(Outcome::Cursor(Some(0))),
        "Ctrl U moves up one page"
    );
}

#[test]
fn fold_outcomes_map_to_shared_fold_actions() {
    assert_eq!(fold_action(&Outcome::ToggleFold), FoldAction::Toggle);
    assert_eq!(fold_action(&Outcome::OpenAll), FoldAction::OpenAll);
    assert_eq!(fold_action(&Outcome::CloseAll), FoldAction::CloseAll);
    assert_eq!(fold_action(&Outcome::Consumed), FoldAction::None);

    let mut folds = FoldState::default();
    assert!(!folds.is_open(2), "rows start closed");
    folds.toggle(2);
    assert!(folds.is_open(2), "z a opens the row under the cursor");
    folds.toggle(2);
    assert!(!folds.is_open(2), "a second toggle closes it");

    folds.unfold_all();
    assert!(folds.is_open(2), "z R opens every row");
    assert!(folds.all_open());
    folds.fold_all();
    assert!(!folds.is_open(2), "z M closes every row");
    assert!(!folds.all_open());

    let mut vim = Vim::new();
    assert_eq!(
        vim.handle(&key("z"), 3),
        Some(Outcome::Consumed),
        "z is a prefix"
    );
    assert_eq!(vim.handle(&key("a"), 3), Some(Outcome::ToggleFold));
    assert_eq!(
        vim.handle(&key("z"), 3),
        Some(Outcome::Consumed),
        "z is a prefix"
    );
    assert_eq!(vim.handle(&key("R"), 3), Some(Outcome::OpenAll));
    assert_eq!(
        vim.handle(&key("z"), 3),
        Some(Outcome::Consumed),
        "z is a prefix"
    );
    assert_eq!(vim.handle(&key("M"), 3), Some(Outcome::CloseAll));
}

#[test]
fn the_q_command_closes_the_session() {
    assert_eq!(vim::parse("q"), vim::Command::Quit);
    assert_eq!(
        shell_request(&vim::Command::Quit),
        ShellRequest::CloseSession
    );

    assert_eq!(vim::parse("help"), vim::Command::Help);
    assert_eq!(shell_request(&vim::Command::Help), ShellRequest::Help);

    assert_eq!(vim::parse("new"), vim::Command::New);
    assert_eq!(shell_request(&vim::Command::New), ShellRequest::None);

    let mut vim = Vim::new();
    assert_eq!(vim.handle(&key(":"), 1), Some(Outcome::CommandLine));
    assert_eq!(vim.handle(&key("q"), 1), Some(Outcome::CommandEdited));
    let enter = KeyEvent {
        key: Key::Enter,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text: None,
    };
    assert_eq!(
        vim.handle(&enter, 1),
        Some(Outcome::CommandRun(vim::Command::Quit)),
        "Enter runs the typed :q"
    );
}

#[test]
fn help_lines_show_shortcuts_and_vim_commands() {
    let lines = help_lines(&kage_desktop::shortcuts::Shortcuts::default());
    let page = lines.join("\n");
    assert!(page.contains("Ctrl N"), "the shortcut table is on the page");
    assert!(page.contains("j k"), "the vim motion table is on the page");
    assert!(page.contains(":q"), "the close command is on the page");
    assert!(page.contains(":help"), "the help command is on the page");
    for (command, description) in VIM_COMMANDS {
        assert!(
            page.contains(command),
            "the help page must list the command {command}"
        );
        assert!(
            page.contains(description),
            "the help page must describe {command}"
        );
    }
}

#[test]
fn insert_and_escape_request_the_composer_focus() {
    assert_eq!(focus_request(&Outcome::Insert), FocusRequest::Composer);
    assert_eq!(focus_request(&Outcome::LeaveInsert), FocusRequest::Clear);
    assert_eq!(focus_request(&Outcome::Cursor(Some(0))), FocusRequest::None);
    assert_eq!(focus_request(&Outcome::Escape), FocusRequest::None);

    let mut vim = Vim::new();
    assert_eq!(vim.handle(&key("i"), 1), Some(Outcome::Insert));
    assert_eq!(vim.mode(), vim::Mode::Insert);
    let escape = KeyEvent {
        key: Key::Escape,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::default(),
        text: None,
    };
    assert_eq!(vim.handle(&escape, 1), Some(Outcome::LeaveInsert));
    assert_eq!(vim.mode(), vim::Mode::Normal);

    let mut vim = Vim::new();
    assert_eq!(vim.handle(&key("a"), 1), Some(Outcome::Insert));
}

#[test]
fn folder_paths_join_with_the_base_separator() {
    assert_eq!(join_folder("/home/user", "src"), "/home/user/src");
    assert_eq!(join_folder("/home/user/", "src"), "/home/user/src");
    assert_eq!(join_folder("/", "src"), "/src");
    assert_eq!(
        join_folder("C:\\Users", "me"),
        "C:\\Users\\me",
        "a Windows base keeps its backslash"
    );
    assert_eq!(
        join_folder("C:\\Users\\", "me"),
        "C:\\Users\\me",
        "a trailing backslash is dropped first"
    );
}
