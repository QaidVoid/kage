//! Headless checks for the smudge workbench: the tab strip's names and
//! order, the pane empty states, the split ratio helper, the file tree's
//! row labels and the terminal line extraction. None of these needs a
//! window.

use kage_client::wire::{
    ContentBlock, DiffContent, FsEntry, FsKind, FsListResult, MessageChunk, ToolCallContent,
    ToolCallStatus, ToolKind,
};
use kage_client::{ToolCallItem, TranscriptItem};
use kage_desktop::ui::brand::{icon_bytes, icon_path};
use kage_desktop::ui::bridge::{DEFAULT_SIDEBAR_RATIO, DEFAULT_WORKBENCH_RATIO, clamp_ratio};
use kage_desktop::ui::controls::{
    CLOSE_GLYPH, TAB_HEIGHT, TAB_ICONS, TABS, WORKBENCH_WIDTH, tab_icon, tab_label,
};
use kage_desktop::ui::workbench::{
    ChangeEntry, EmptyKind, FileRow, change_entries, changes_header, diff_chip_text, diff_chips,
    diff_stat_text, fetch_entries, fetch_paragraphs, file_row_label, file_rows, select_on_press,
    terminal_lines,
};
use serde_json::json;

/// Tool call for the fixtures below.
fn call(id: &str, kind: ToolKind, title: &str) -> ToolCallItem {
    ToolCallItem {
        tool_call_id: id.to_owned(),
        name: None,
        locations: None,
        title: title.to_owned(),
        kind,
        status: ToolCallStatus::Completed,
        content: Vec::new(),
        raw_output: None,
        input: None,
        swarm: None,
        took_ms: None,
    }
}

/// One text content block, as the shell tool streams its output.
fn content(text: &str) -> ToolCallContent {
    ToolCallContent::Content(kage_client::wire::MessageChunk {
        content: ContentBlock::Text(kage_client::wire::TextContent {
            text: text.to_owned(),
        }),
        meta: None,
    })
}

#[test]
fn the_five_tabs_have_their_names_in_head_order() {
    assert_eq!(TABS, ["Changes", "Files", "Agents", "Terminal", "Browser"]);
    assert_eq!(TABS.len(), 5);
    assert_eq!(TABS.first(), Some(&"Changes"));
    assert_eq!(TABS.last(), Some(&"Browser"));
    assert_eq!(tab_label(4), Some("Browser"), "the egui head's fifth tab");
}

#[test]
fn each_tab_leads_with_its_icon_in_the_same_order() {
    assert_eq!(
        TAB_ICONS,
        ["file-diff", "folder", "users", "terminal", "globe"]
    );
    assert_eq!(TAB_ICONS.len(), TABS.len());
    assert_eq!(tab_label(0), Some("Changes"));
    assert_eq!(tab_icon(0), Some("file-diff"));
    assert_eq!(tab_icon(1), Some("folder"));
    assert_eq!(tab_icon(2), Some("users"));
    assert_eq!(tab_icon(3), Some("terminal"));
    assert_eq!(tab_label(4), Some("Browser"));
    assert_eq!(tab_icon(4), Some("globe"));
    assert_eq!(tab_label(5), None);
    assert_eq!(tab_icon(5), None);
    assert_eq!(CLOSE_GLYPH, "\u{d7}");
    assert_eq!(TAB_HEIGHT, 30.0, "the egui tab strip's height");
}

#[test]
fn every_tab_icon_name_maps_to_a_real_asset() {
    for name in TAB_ICONS {
        let path = icon_path(name);
        assert!(path.starts_with("../../assets/icons/"), "{name}: {path}");
        assert!(path.ends_with(".svg"), "{name}: {path}");
        assert!(!path.contains("circle.svg"), "{name} must not fall back");
        assert!(
            icon_bytes(name).starts_with(b"<svg"),
            "{name} must rasterize a real icon"
        );
    }
    // The three new names keep their own asset, not a shared fallback.
    assert_eq!(icon_path("file-diff"), "../../assets/icons/file-diff.svg");
    assert_eq!(icon_path("users"), "../../assets/icons/users.svg");
    assert_eq!(icon_path("terminal"), "../../assets/icons/terminal.svg");
    assert!(icon_bytes("file-diff") != icon_bytes("users"));
}

/// An edit call like the replay's: the path and the two texts live in
/// `input`, with no `Diff` content block.
fn raw_edit(id: &str, path: &str, old: &str, new: &str) -> ToolCallItem {
    ToolCallItem {
        input: Some(json!({
            "path": path,
            "oldText": old,
            "newText": new,
        })),
        ..call(id, ToolKind::Edit, "edit")
    }
}

/// An edit call whose engine reported structured diff content.
fn diff_edit(id: &str, path: &str, old: &str, new: &str) -> ToolCallItem {
    ToolCallItem {
        content: vec![ToolCallContent::Diff(DiffContent {
            path: path.to_owned(),
            old_text: (!old.is_empty()).then(|| old.to_owned()),
            new_text: new.to_owned(),
        })],
        ..call(id, ToolKind::Edit, "edit")
    }
}

#[test]
fn a_replay_edit_is_extracted_from_its_raw_input() {
    let items = [TranscriptItem::ToolCall(raw_edit(
        "call-edit",
        "src/main.rs",
        "let n: Option<String> = None;",
        "let Some(n) = n else { return; };",
    ))];
    let changes: Vec<ChangeEntry> = change_entries(&items);
    assert_eq!(changes.len(), 1, "the replay's one edited file");
    assert_eq!(changes[0].path, "src/main.rs");
    assert_eq!(changes[0].calls, ["call-edit"]);
    assert_eq!((changes[0].add, changes[0].del), (1, 1), "one line swapped");
    assert!(!changes[0].created);
}

#[test]
fn a_structured_diff_counts_only_the_replaced_middle() {
    let items = [
        TranscriptItem::ToolCall(diff_edit(
            "c1",
            "src/main.rs",
            "same\nold\nsame",
            "same\nnew1\nnew2\nsame",
        )),
        TranscriptItem::ToolCall(diff_edit("c2", "new.rs", "", "x\ny")),
        TranscriptItem::ToolCall(call("c3", ToolKind::Read, "read")),
    ];
    let changes = change_entries(&items);
    assert_eq!(changes.len(), 2, "only edit calls make change rows");
    assert_eq!((changes[0].add, changes[0].del), (2, 1));
    assert_eq!((changes[1].add, changes[1].del), (2, 0));
    assert!(changes[1].created, "no old text means the file is new");
}

#[test]
fn repeated_edits_of_one_path_fold_into_one_row() {
    let items = [
        TranscriptItem::ToolCall(raw_edit("c1", "a.rs", "one\n", "two\n")),
        TranscriptItem::ToolCall(raw_edit("c2", "a.rs", "two\n", "three\nfour\n")),
        TranscriptItem::ToolCall(raw_edit("c3", "b.rs", "x\n", "y\n")),
    ];
    let changes = change_entries(&items);
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].path, "a.rs");
    assert_eq!((changes[0].add, changes[0].del), (3, 2));
    assert_eq!(changes[0].calls, ["c1", "c2"], "each has its diff");
}

#[test]
fn an_edit_that_failed_is_no_change() {
    let failed = ToolCallItem {
        status: ToolCallStatus::Failed,
        ..raw_edit("c1", "a.rs", "one", "two")
    };
    assert!(change_entries(&[TranscriptItem::ToolCall(failed)]).is_empty());
}

#[test]
fn a_unified_diff_in_text_supplies_the_stats_when_input_has_none() {
    let call = ToolCallItem {
        content: vec![ToolCallContent::Content(MessageChunk {
            content: ContentBlock::text("--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n"),
            meta: None,
        })],
        ..call("c1", ToolKind::Edit, "edit")
    };
    let changes = change_entries(&[TranscriptItem::ToolCall(call)]);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "edit", "no path in the input or diff");
    assert_eq!((changes[0].add, changes[0].del), (1, 1));
}

#[test]
fn change_header_and_stats_match_the_reference_panel() {
    assert_eq!(changes_header(1), "1 FILE CHANGED");
    assert_eq!(changes_header(2), "2 FILES CHANGED");
    assert_eq!(diff_stat_text(8, 0), "+8");
    assert_eq!(diff_stat_text(3, 2), "+3 -2");
    assert_eq!(diff_stat_text(0, 4), "-4");
    assert_eq!(diff_stat_text(0, 0), "");
}

#[test]
fn the_header_paints_total_additions_and_deletions_as_chips() {
    // The replay fixture has one edit, +1 -1: the header reads "1 FILE
    // CHANGED" with a green "+1" chip and a red "-1" chip at the right.
    let items = [TranscriptItem::ToolCall(raw_edit(
        "call-edit",
        "src/main.rs",
        "let n: Option<String> = None;",
        "let Some(n) = n else { return; };",
    ))];
    let changes = change_entries(&items);
    let add: usize = changes.iter().map(|entry| entry.add).sum();
    let del: usize = changes.iter().map(|entry| entry.del).sum();
    assert_eq!(changes_header(changes.len()), "1 FILE CHANGED");
    assert_eq!(
        diff_chips(add, del),
        ["+1", "-1"],
        "two chips, not one text"
    );
}

#[test]
fn additions_and_deletions_format_as_signed_chips_and_skip_zero() {
    assert_eq!(diff_chips(8, 0), ["+8"], "no red chip at zero deletions");
    assert_eq!(diff_chips(0, 4), ["-4"], "no green chip at zero additions");
    assert_eq!(diff_chips(3, 2), ["+3", "-2"]);
    assert!(diff_chips(0, 0).is_empty());
    assert_eq!(diff_chip_text(8, true), "+8");
    assert_eq!(diff_chip_text(1, false), "-1");
}

#[test]
fn pressing_the_file_row_and_select_choose_the_same_entry() {
    // Both the full-width file band and the Select row write the row's id
    // to the same signal; neither clears it when already chosen.
    let id = "call-edit";
    assert_eq!(select_on_press(None, id).as_deref(), Some(id));
    assert_eq!(select_on_press(Some("other"), id).as_deref(), Some(id));
    assert_eq!(select_on_press(Some(id), id).as_deref(), Some(id));
    let chosen = select_on_press(None, id);
    assert!(chosen.is_some_and(|chosen| chosen == id));
}

#[test]
fn the_close_button_clears_the_open_signal_and_tab_selection_survives() {
    use smudge::core::reactive::{RwSignal, prelude::*};

    // The overlay opens while this signal is true and the X writes false
    // to it, the same binding the view uses.
    let open = RwSignal::new(true);
    let tab = RwSignal::new(0usize);
    assert!(open.get());
    open.set(false);
    assert!(!open.get(), "the X closes the overlay");
    assert_eq!(tab.get(), 0, "closing leaves the selected tab alone");

    tab.set(3);
    assert_eq!(tab.get(), 3);
    assert_eq!(tab_label(tab.get()), Some("Terminal"));
    assert_eq!(WORKBENCH_WIDTH, 460.0);
    assert_eq!(CLOSE_GLYPH, "\u{d7}");
}

#[test]
fn the_empty_states_name_their_pane() {
    assert!(EmptyKind::NoSession.text().contains("Start a session"));
    assert_eq!(
        EmptyKind::NoChanges.text(),
        "No file changes in this session yet."
    );
    assert!(
        EmptyKind::Listing
            .text()
            .contains("Listing the session workdir")
    );
    assert_eq!(
        EmptyKind::NoFiles.text(),
        "The workdir has no files to show."
    );
    assert!(EmptyKind::NoAgents.text().contains("No agents yet"));
    assert_eq!(
        EmptyKind::NoTerminal.text(),
        "Shell commands and their output collect here."
    );
    assert!(EmptyKind::NoFetches.text().contains("fetches"));
    assert_ne!(EmptyKind::NoSession.text(), EmptyKind::NoAgents.text());
}

#[test]
fn the_default_ratios_leave_room_for_both_panes() {
    assert!((0.0..=1.0).contains(&DEFAULT_SIDEBAR_RATIO));
    assert!((0.0..=1.0).contains(&DEFAULT_WORKBENCH_RATIO));
    assert_eq!(
        clamp_ratio(DEFAULT_SIDEBAR_RATIO, 0.0, 0.0),
        DEFAULT_SIDEBAR_RATIO
    );
    assert_eq!(
        clamp_ratio(DEFAULT_WORKBENCH_RATIO, 0.0, 0.0),
        DEFAULT_WORKBENCH_RATIO
    );
}

#[test]
fn clamp_ratio_holds_the_lower_bound() {
    assert_eq!(clamp_ratio(-1.0, 0.2, 0.2), 0.2);
    assert_eq!(clamp_ratio(0.1, 0.3, 0.1), 0.3);
    assert_eq!(clamp_ratio(f32::NAN, 0.25, 0.25), 0.25);
}

#[test]
fn clamp_ratio_holds_the_upper_bound() {
    assert_eq!(clamp_ratio(2.0, 0.1, 0.2), 0.8);
    assert_eq!(clamp_ratio(0.9, 0.0, 0.4), 0.6);
    assert_eq!(clamp_ratio(1.0, 0.5, 0.5), 0.5);
}

#[test]
fn clamp_ratio_keeps_values_inside_the_bounds() {
    assert_eq!(clamp_ratio(0.5, 0.1, 0.2), 0.5);
    assert_eq!(clamp_ratio(0.3, 0.1, 0.4), 0.3);
}

#[test]
fn a_file_row_names_its_depth_and_kind() {
    let listing = FsListResult {
        entries: vec![
            FsEntry {
                path: "src".to_owned(),
                kind: FsKind::Directory,
                size: 0,
            },
            FsEntry {
                path: "src/main.rs".to_owned(),
                kind: FsKind::File,
                size: 4301,
            },
        ],
        truncated: false,
    };
    let rows: Vec<FileRow> = file_rows(&listing);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].name, "src");
    assert_eq!(rows[0].depth, 0);
    assert!(rows[0].folder);
    assert_eq!(file_row_label(&rows[0]), "src/");
    assert_eq!(rows[1].name, "main.rs");
    assert_eq!(rows[1].depth, 1);
    assert!(!rows[1].folder);
    assert_eq!(file_row_label(&rows[1]), "  main.rs  (4.2 KB)");
}

#[test]
fn a_terminal_line_takes_its_command_and_output_from_a_fixture() {
    let run = ToolCallItem {
        content: vec![content("stdout:\nline one\nline two\nexit: 0")],
        input: Some(json!({"command": "  cargo test  "})),
        raw_output: Some(json!({"exitCode": 0})),
        ..call("c1", ToolKind::Execute, "shell")
    };
    let other = call("c2", ToolKind::Read, "read");
    let lines = terminal_lines(&[
        TranscriptItem::ToolCall(run),
        TranscriptItem::ToolCall(other),
    ]);
    assert_eq!(lines.len(), 1, "only execute calls make terminal lines");
    assert_eq!(lines[0].command, "cargo test", "the command is trimmed");
    assert_eq!(lines[0].output, "line one\nline two", "the framing drops");
    assert_eq!(lines[0].exit, Some(0));
    assert_eq!(lines[0].phase, "Done");
}

#[test]
fn a_terminal_line_reports_a_failure_and_a_running_call() {
    let failed = ToolCallItem {
        status: ToolCallStatus::Failed,
        raw_output: Some(json!({"exit_code": 2})),
        ..call("c1", ToolKind::Execute, "shell")
    };
    let running = ToolCallItem {
        status: ToolCallStatus::InProgress,
        ..call("c2", ToolKind::Execute, "shell")
    };
    let lines = terminal_lines(&[
        TranscriptItem::ToolCall(failed),
        TranscriptItem::ToolCall(running),
    ]);
    assert_eq!(lines[0].exit, Some(2));
    assert_eq!(lines[0].phase, "Failed");
    assert_eq!(lines[1].phase, "Running");
    assert_eq!(lines[1].output, "");
}

#[test]
fn a_fetched_page_names_its_final_url_and_splits_its_text() {
    let page = ToolCallItem {
        content: vec![content("# Title\n\nfirst paragraph\n\nsecond paragraph")],
        raw_output: Some(json!({"url": "https://example.com/final"})),
        ..call("c1", ToolKind::Fetch, "https://example.com/start")
    };
    let entries = fetch_entries(&[TranscriptItem::ToolCall(page)]);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].url, "https://example.com/final");
    assert_eq!(
        fetch_paragraphs(&entries[0].text),
        ["# Title", "first paragraph", "second paragraph"]
    );
}

#[test]
fn a_page_that_could_not_be_fetched_keeps_its_address() {
    let page = ToolCallItem {
        status: ToolCallStatus::Failed,
        content: vec![content("connection refused")],
        input: Some(json!({"url": "https://example.com/gone"})),
        ..call("c1", ToolKind::Fetch, "web_fetch")
    };
    let entries = fetch_entries(&[TranscriptItem::ToolCall(page)]);
    assert!(entries[0].failed);
    assert_eq!(entries[0].url, "https://example.com/gone");
}

mod pointer {
    use std::rc::Rc;

    use kage_client::{Frame, RequestId};
    use kage_desktop::store::Store;
    use kage_desktop::transport::Event;
    use kage_desktop::ui::{bridge::AppState, controls::wb_pane, theme::theme_for};
    use serde_json::{Value, json};
    use smudge::core::app::{App, AppConfig, RepaintMode};
    use smudge::core::input::{InputEvent, Key, KeyEvent, Modifiers, PointerButton};
    use smudge::core::semantics::{Role, SemanticsNode};
    use smudge::prelude::*;

    fn outgoing(store: &mut Store, method: &str) -> (RequestId, Value) {
        store
            .take_outgoing()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Request {
                    id,
                    method: sent,
                    params,
                } if sent == method => Some((id, params)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected a {method} request"))
    }

    fn mount() -> (App, Rc<AppState>) {
        TextSystem::bundled_only().install();
        let mut store = Store::empty();
        store.new_session();
        let (id, _) = outgoing(&mut store, "session/new");
        store.absorb(Frame::Success {
            id,
            result: json!({"sessionId": "parent"}),
        });
        let state = Rc::new(AppState::new(store));
        state.workbench_open.set(true);
        let build = Rc::clone(&state);
        let mut app = App::new(
            AppConfig {
                viewport: Size::new(1920.0, 1080.0),
                scale: 1.0,
                clear_color: Color::WHITE.into(),
                repaint: RepaintMode::Damage,
            },
            move || {
                row()
                    .justify_content(Justify::End)
                    .width(pct(100.0))
                    .height(pct(100.0))
                    .child(panel().width(px(460.0)).height(pct(100.0)).child(wb_pane(
                        build.workbench_handles(),
                        build.workbench_open.clone(),
                    )))
            },
        );
        theme_for(true).install(&mut app);
        settle(&mut app);
        (app, state)
    }

    fn node(app: &App, text: &str) -> Option<SemanticsNode> {
        app.semantics_nodes()
            .into_iter()
            .find(|node| node.label.as_deref() == Some(text) || node.value.as_deref() == Some(text))
    }

    fn visible(app: &App, text: &str) -> SemanticsNode {
        node(app, text).unwrap_or_else(|| panic!("missing {text:?}"))
    }

    fn settle(app: &mut App) {
        for _ in 0..4 {
            app.frame();
        }
    }

    fn press(app: &mut App, text: &str) {
        let bounds = visible(app, text).bounds;
        assert!(
            bounds.width() > 0.0 && bounds.height() > 0.0,
            "{text}: {bounds:?}"
        );
        let position = Point {
            x: (bounds.x0 + bounds.x1) / 2.0,
            y: (bounds.y0 + bounds.y1) / 2.0,
        };
        app.handle_event(InputEvent::PointerMoved {
            pointer: smudge::core::input::Pointer::MOUSE,
            position,
        });
        app.handle_event(InputEvent::PointerDown {
            pointer: smudge::core::input::Pointer::MOUSE,
            position,
            button: PointerButton::Primary,
        });
        app.handle_event(InputEvent::PointerUp {
            pointer: smudge::core::input::Pointer::MOUSE,
            position,
            button: PointerButton::Primary,
        });
        settle(app);
    }

    fn update(app: &mut App, state: &AppState, session: &str, value: Value) {
        state.apply_event(&Event::Frame(Frame::Notification {
            method: "session/update".to_owned(),
            params: json!({"sessionId": session, "update": value}),
        }));
        settle(app);
    }

    fn reply(app: &mut App, state: &AppState, id: RequestId, result: Value) {
        state.apply_event(&Event::Frame(Frame::Success { id, result }));
        settle(app);
    }

    /// A finished edit of `src/a.rs` that replaces `old` by `new`.
    fn edit(app: &mut App, state: &AppState, id: &str, old: &str, new: &str) {
        update(
            app,
            state,
            "parent",
            json!({
                "sessionUpdate": "tool_call", "toolCallId": id, "title": "edit",
                "kind": "edit", "status": "completed",
                "rawInput": {"path": "/work/src/a.rs", "oldText": old, "newText": new},
            }),
        );
    }

    #[test]
    fn the_changes_tab_shows_every_edit_until_a_restore_puts_it_back() {
        let (mut app, state) = mount();
        let prompt = |app: &mut App, text: &str| {
            let chunk = json!({"sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": text}});
            update(app, &state, "parent", chunk);
        };
        prompt(&mut app, "first turn");
        edit(&mut app, &state, "one", "a", "b");
        prompt(&mut app, "second turn");
        edit(&mut app, &state, "two", "b", "c");
        edit(&mut app, &state, "three", "c", "d");
        for title in ["Change 1 of 3", "Change 2 of 3", "Change 3 of 3"] {
            visible(&app, title);
        }

        let restore = |app: &mut App, redo: bool| {
            let mut store = state.store.borrow_mut();
            store.restore_files(redo, kage_client::wire::ChangedFiles::Ask);
            let (id, _) = outgoing(&mut store, "_kage/session/restore");
            drop(store);
            let wrote = json!({"files": ["src/a.rs"], "changed": []});
            reply(app, &state, id, wrote);
        };
        restore(&mut app, false);
        visible(&app, "/work/src/a.rs");
        assert!(node(&app, "Change 1 of 3").is_none(), "one edit is left");
        restore(&mut app, false);
        assert!(node(&app, "/work/src/a.rs").is_none(), "nothing is left");
        restore(&mut app, true);
        visible(&app, "/work/src/a.rs");
    }

    #[test]
    fn a_rewind_of_the_files_takes_their_edits_out_of_the_changes_tab() {
        let (mut app, state) = mount();
        for (text, edited) in [("first turn", "one"), ("second turn", "two")] {
            let chunk = json!({"sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": text}});
            update(&mut app, &state, "parent", chunk);
            edit(&mut app, &state, edited, "a", "b");
        }
        visible(&app, "Change 1 of 2");

        let answer = |app: &mut App, method: &str| {
            let (id, _) = outgoing(&mut state.store.borrow_mut(), method);
            let wrote = json!({"files": ["src/a.rs"], "changed": []});
            reply(app, &state, id, wrote);
        };
        let mut store = state.store.borrow_mut();
        let items = &store.active_session().expect("a session is open").items;
        let first = items
            .iter()
            .position(|item| matches!(item, kage_client::TranscriptItem::User { .. }))
            .expect("the first turn has a prompt");
        store.rewind(
            first,
            kage_client::wire::RewindWhat::Files,
            kage_client::wire::ChangedFiles::Ask,
        );
        drop(store);
        answer(&mut app, "_kage/session/rewind");
        assert!(node(&app, "/work/src/a.rs").is_none(), "nothing is left");

        let changed = kage_client::wire::ChangedFiles::Ask;
        state.store.borrow_mut().restore_files(true, changed);
        answer(&mut app, "_kage/session/restore");
        visible(&app, "Change 1 of 2");
    }

    #[test]
    fn the_files_tab_lists_again_after_a_call_that_can_write() {
        let (mut app, state) = mount();
        let list = |app: &mut App, names: &[&str]| {
            let (id, _) = outgoing(&mut state.store.borrow_mut(), "_kage/fs");
            let entries: Vec<Value> = names
                .iter()
                .map(|name| json!({"path": name, "kind": "file", "size": 1}))
                .collect();
            let listing = json!({"op": "list", "entries": entries, "truncated": false});
            reply(app, &state, id, listing);
        };
        press(&mut app, "Files");
        list(&mut app, &["old.rs"]);
        visible(&app, "old.rs");

        edit(&mut app, &state, "one", "a", "b");
        list(&mut app, &["new.rs"]);
        visible(&app, "new.rs");
        assert!(node(&app, "old.rs").is_none(), "what is gone leaves");

        press(&mut app, "Changes");
        press(&mut app, "Files");
        list(&mut app, &["newer.rs"]);
        visible(&app, "newer.rs");
    }

    #[test]
    fn the_agents_of_a_swarm_carry_the_names_of_their_items() {
        let (mut app, state) = mount();
        press(&mut app, "Agents");
        for (index, item) in ["store.rs", "client.rs"].into_iter().enumerate() {
            update(
                &mut app,
                &state,
                "parent",
                json!({"sessionUpdate": "subagent_update", "subagentSessionId": item,
                    "state": "running", "name": "explore", "task": "Review every module",
                    "swarm": {"id": "batch", "item": item, "index": index, "total": 2}}),
            );
        }
        visible(&app, "store.rs");
        visible(&app, "client.rs");
    }

    #[test]
    fn browser_replaces_its_empty_state_when_a_fetch_finishes() {
        let (mut app, state) = mount();
        press(&mut app, "Browser");
        assert_eq!(visible(&app, "Browser").role, Role::Tab);
        assert_eq!(visible(&app, "Browser").selected, Some(true));
        update(
            &mut app,
            &state,
            "parent",
            json!({
                "sessionUpdate": "tool_call", "toolCallId": "fetch", "title": "https://example.com/start",
                "kind": "fetch", "status": "in_progress"
            }),
        );
        update(
            &mut app,
            &state,
            "parent",
            json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "fetch", "status": "completed",
                "rawOutput": {"url": "https://example.com/final"},
                "content": [{"type": "content", "content": {"type": "text", "text": "Page body arrives after opening Browser."}}]
            }),
        );
        visible(&app, "https://example.com/final");
        visible(&app, "Page body arrives after opening Browser.");
    }

    #[test]
    fn files_lists_and_previews_an_answer_without_switching_tabs() {
        let (mut app, state) = mount();
        press(&mut app, "Files");
        let (listing, params) = outgoing(&mut state.store.borrow_mut(), "_kage/fs");
        assert_eq!(params["op"], "list");
        reply(
            &mut app,
            &state,
            listing,
            json!({"op": "list", "truncated": false, "entries": [
                {"path": "README.md", "kind": "file", "size": 23}
            ]}),
        );
        press(&mut app, "README.md");
        let (read, params) = outgoing(&mut state.store.borrow_mut(), "_kage/fs");
        assert_eq!(params["op"], "read");
        assert_eq!(params["path"], "README.md");
        reply(
            &mut app,
            &state,
            read,
            json!({"op": "read", "binary": false, "truncated": false,
                "content": "The current file preview"
            }),
        );
        visible(&app, "The current file preview");
        state
            .composer_text
            .set(smudge::text::TextDocument::from("Review"));
        press(&mut app, "Mention in composer");
        assert_eq!(state.composer_text.get().to_string(), "Review @README.md ");
    }

    #[test]
    fn enter_and_space_press_the_focused_control() {
        let (mut app, _state) = mount();
        for (name, key) in [("Files", Key::Enter), ("Agents", Key::Space)] {
            let tab = visible(&app, name).id;
            assert!(app.request_focus(tab), "{name} takes the focus");
            app.handle_event(InputEvent::Key(KeyEvent {
                key,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::default(),
                text: None,
            }));
            settle(&mut app);
            assert_eq!(visible(&app, name).selected, Some(true));
        }
    }

    #[test]
    fn changes_selects_and_opens_the_selected_file_from_its_detail_bar() {
        let (mut app, state) = mount();
        for (id, path) in [("edit-1", "src/lib.rs"), ("edit-2", "src/main.rs")] {
            update(
                &mut app,
                &state,
                "parent",
                json!({
                    "sessionUpdate": "tool_call", "toolCallId": id, "title": "edit",
                    "kind": "edit", "status": "completed",
                    "rawInput": { "path": path, "oldText": "let n = 1;", "newText": "let n = 2;" }
                }),
            );
        }
        assert_eq!(visible(&app, "src/lib.rs").selected, Some(true));
        assert_eq!(visible(&app, "src/main.rs").selected, Some(false));
        press(&mut app, "src/main.rs");
        assert_eq!(visible(&app, "src/main.rs").selected, Some(true));
        visible(&app, "Changes to src/main.rs");
        press(&mut app, "Open file");
        assert_eq!(visible(&app, "Files").selected, Some(true));
        let (read, params) = outgoing(&mut state.store.borrow_mut(), "_kage/fs");
        assert_eq!(params["op"], "read");
        assert_eq!(params["path"], "src/main.rs");
        reply(
            &mut app,
            &state,
            read,
            json!({"op": "read", "binary": false, "truncated": false,
                "content": "let n = 2;"
            }),
        );
        visible(&app, "let n = 2;");
    }

    #[test]
    fn agents_filters_opens_and_stops_the_live_child_without_leaving_the_parent() {
        let (mut app, state) = mount();
        press(&mut app, "Agents");
        update(
            &mut app,
            &state,
            "parent",
            json!({
                "sessionUpdate": "subagent_update", "subagentSessionId": "child",
                "name": "explorer", "task": "Inspect the README", "state": "running", "background": true
            }),
        );
        update(
            &mut app,
            &state,
            "parent",
            json!({
                "sessionUpdate": "subagent_update", "subagentSessionId": "done",
                "name": "writer", "state": "completed"
            }),
        );
        visible(&app, "explorer");
        visible(&app, "writer");
        press(&mut app, "Background");
        assert!(node(&app, "writer").is_none());
        press(&mut app, "explorer");
        let (load, params) = outgoing(&mut state.store.borrow_mut(), "session/load");
        assert_eq!(params["sessionId"], "child");
        reply(&mut app, &state, load, json!({}));
        update(
            &mut app,
            &state,
            "child",
            json!({
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Child report"}
            }),
        );
        visible(&app, "Child report");
        press(&mut app, "Stop");
        assert!(state.store.borrow_mut().take_outgoing().iter().any(|frame| matches!(frame,
            Frame::Notification { method, params } if method == "session/cancel" && params["sessionId"] == "child"
        )));
        assert_eq!(state.store.borrow().active_id(), Some("parent"));
        press(&mut app, "\u{2190} Agents");
        assert!(node(&app, "Child report").is_none());
        visible(&app, "explorer");
    }

    /// The command of a call follows the call itself, which still waits.
    #[test]
    fn terminal_shows_a_command_that_waits_for_approval() {
        let (mut app, state) = mount();
        press(&mut app, "Terminal");
        let mut call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "shell", "title": "shell",
            "kind": "execute", "status": "pending", "rawInput": {}
        });
        update(&mut app, &state, "parent", call.clone());
        call["sessionUpdate"] = json!("tool_call_update");
        call["title"] = json!("cargo publish");
        call["rawInput"] = json!({"command": "cargo publish"});
        update(&mut app, &state, "parent", call);
        visible(&app, "cargo publish");
    }

    #[test]
    fn terminal_includes_child_runs_and_the_latest_run_can_close() {
        let (mut app, state) = mount();
        press(&mut app, "Terminal");
        update(
            &mut app,
            &state,
            "parent",
            json!({
                "sessionUpdate": "tool_call", "toolCallId": "shell", "title": "cargo fmt",
                "kind": "execute", "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "stdout:\nParent shell output\nexit: 0"}}]
            }),
        );
        visible(&app, "Parent shell output");
        press(&mut app, "cargo fmt");
        assert!(node(&app, "Parent shell output").is_none());
        update(
            &mut app,
            &state,
            "parent",
            json!({
                "sessionUpdate": "subagent_update", "subagentSessionId": "child",
                "name": "explorer", "state": "running"
            }),
        );
        update(
            &mut app,
            &state,
            "child",
            json!({
                "sessionUpdate": "tool_call", "toolCallId": "shell", "title": "cargo test",
                "kind": "execute", "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "stdout:\nChild shell output\nexit: 0"}}]
            }),
        );
        visible(&app, "explorer");
        visible(&app, "Child shell output");
        press(&mut app, "cargo test");
        assert!(node(&app, "Child shell output").is_none());
        press(&mut app, "Changes");
        press(&mut app, "Terminal");
        assert!(node(&app, "Child shell output").is_none());
        press(&mut app, "cargo test");
        visible(&app, "Child shell output");
        press(&mut app, "Close workbench");
        assert!(!state.workbench_open.get());
    }
}
