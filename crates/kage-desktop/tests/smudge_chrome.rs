//! Pure checks for the smudge chrome: breadcrumb, keycaps, session groups,
//! selection, footer labels and the session menu's actions. None of these
//! need a window or a reactive runtime.

use kage_desktop::smudge_app::sidebar::{
    ADD_GLYPH, BRAND_GLYPH, FOOTER_DETAIL, FOOTER_NAME, LIST_MENU_GLYPH, NEW_KEYCAP, SEARCH_KEYCAP,
    SECTION_TITLE, SessionEntry, VERSION, footer_lines, group_name, group_sessions, is_selected,
};
use kage_desktop::smudge_app::topbar::{
    MENU_ACTIONS, MENU_GLYPH, NO_SESSION, SEARCH_PLACEHOLDER, breadcrumb, project_from_cwd,
};

fn session(id: &str, cwd: Option<&str>, title: &str) -> (String, Option<String>, String) {
    (id.to_owned(), cwd.map(str::to_owned), title.to_owned())
}

#[test]
fn breadcrumb_joins_project_and_title() {
    assert_eq!(
        breadcrumb("tmp", "Fix the null dereference in main"),
        "tmp / Fix the null dereference in main"
    );
    assert_eq!(breadcrumb("", "Only a title"), "Only a title");
    assert_eq!(breadcrumb("only-project", ""), "only-project");
    assert_eq!(breadcrumb("", ""), NO_SESSION);
}

#[test]
fn breadcrumb_trims_whitespace_before_joining() {
    assert_eq!(breadcrumb("  tmp  ", "  Fix it "), "tmp / Fix it");
    assert_eq!(breadcrumb("  ", "  "), NO_SESSION);
}

#[test]
fn project_name_uses_the_last_path_component() {
    assert_eq!(
        project_from_cwd(Some("/workspace/tmp"), "No project"),
        "tmp"
    );
    assert_eq!(
        project_from_cwd(Some("/workspace/tmp/"), "No project"),
        "tmp"
    );
    assert_eq!(project_from_cwd(Some(""), "No project"), "No project");
    assert_eq!(project_from_cwd(None, "No project"), "No project");
}

#[test]
fn keycaps_name_the_two_shortcuts() {
    assert_eq!(NEW_KEYCAP, "Ctrl+N");
    assert_eq!(SEARCH_KEYCAP, "Ctrl+K");
    assert!(NEW_KEYCAP.ends_with('N'));
    assert!(SEARCH_KEYCAP.ends_with('K'));
    assert!(NEW_KEYCAP.contains('+'));
    assert!(SEARCH_KEYCAP.contains('+'));
}

#[test]
fn chrome_labels_match_the_shadow_shell() {
    assert_eq!(SECTION_TITLE, "SESSIONS");
    assert_eq!(LIST_MENU_GLYPH, "\u{2261}");
    assert_eq!(ADD_GLYPH, "+");
    assert!(!BRAND_GLYPH.is_empty());
    assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
    assert_eq!(MENU_GLYPH, "\u{b7}\u{b7}\u{b7}");
    assert!(!SEARCH_PLACEHOLDER.is_empty());
}

#[test]
fn group_count_counts_its_own_sessions() {
    let groups = group_sessions(
        &[
            session("a", Some("/workspace/tmp"), "First"),
            session("b", Some("/workspace/tmp"), "Second"),
            session("c", Some("/workspace/other"), "Third"),
        ],
        "No project",
    );
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].name, "tmp");
    assert_eq!(groups[0].count(), 2);
    assert_eq!(groups[1].name, "other");
    assert_eq!(groups[1].count(), 1);
}

#[test]
fn sessions_without_a_project_share_the_fallback_group() {
    let groups = group_sessions(
        &[
            session("a", None, "First"),
            session("b", Some("/tmp/project"), "Second"),
            session("c", None, "Third"),
        ],
        "No project",
    );
    assert_eq!(groups[0].name, "No project");
    assert_eq!(groups[0].count(), 2);
    assert_eq!(groups[1].name, "project");
    assert_eq!(groups[1].count(), 1);
    assert_eq!(group_name(None, "No project"), "No project");
}

#[test]
fn only_the_active_session_row_is_marked_selected() {
    let first = SessionEntry {
        id: "a".to_owned(),
        title: "First".to_owned(),
    };
    let second = SessionEntry {
        id: "b".to_owned(),
        title: "Second".to_owned(),
    };
    assert!(is_selected(&first, Some("a")));
    assert!(!is_selected(&second, Some("a")));
    assert!(!is_selected(&first, Some("b")));
    assert!(!is_selected(&first, None));
}

#[test]
fn footer_lines_fall_back_for_empty_link_fields() {
    assert_eq!(
        footer_lines("replay", "recorded transcript"),
        [FOOTER_NAME.to_owned(), FOOTER_DETAIL.to_owned()]
    );
    assert_eq!(
        footer_lines("", ""),
        [FOOTER_NAME.to_owned(), FOOTER_DETAIL.to_owned()]
    );
    assert_eq!(
        footer_lines("  ", "recorded session"),
        [FOOTER_NAME.to_owned(), "recorded session".to_owned()]
    );
    let lines = footer_lines("kage rpc", "kage rpc \u{b7} local");
    assert_eq!(lines[0], "kage rpc");
    assert_eq!(lines[1], "kage rpc \u{b7} local");
}

#[test]
fn menu_lists_every_session_action_once() {
    assert_eq!(MENU_ACTIONS.len(), 7);
    for name in [
        "Pin", "Fork", "Compact", "Export", "CopyId", "Close", "Archive",
    ] {
        assert_eq!(MENU_ACTIONS.iter().filter(|item| **item == name).count(), 1);
    }
}
