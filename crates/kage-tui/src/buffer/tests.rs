//! Tests for the conversation buffer.

use serde_json::json;

use super::*;

#[test]
fn block_at_screen_row_returns_block_under_click() {
    let mut buf = Buffer::new();
    buf.push_user("hi");
    buf.push_user("hello");
    buf.set_last_block_screen_rows(vec![(0, 5, 8), (1, 8, 12)]);
    assert_eq!(buf.block_at_screen_row(5), Some(0));
    assert_eq!(buf.block_at_screen_row(7), Some(0));
    assert_eq!(buf.block_at_screen_row(8), Some(1));
    assert_eq!(buf.block_at_screen_row(11), Some(1));
    assert_eq!(buf.block_at_screen_row(12), None);
    assert_eq!(buf.block_at_screen_row(4), None);
}

#[test]
fn screen_top_of_returns_first_row_for_idx() {
    let mut buf = Buffer::new();
    buf.push_user("first");
    buf.set_last_block_screen_rows(vec![(0, 10, 14)]);
    assert_eq!(buf.screen_top_of(0), Some(10));
    assert_eq!(buf.screen_top_of(1), None);
}

#[test]
fn cached_height_misses_when_width_differs() {
    let mut buf = Buffer::new();
    buf.push_user("hello");
    buf.set_cached_height(0, 80, 3);
    assert_eq!(buf.cached_height(0, 80), Some(3));
    assert_eq!(buf.cached_height(0, 100), None);
}

#[test]
fn append_keeps_growing_block_cache_until_window_expires() {
    let mut buf = Buffer::new();
    buf.push_user("first");
    buf.begin_assistant();
    buf.set_cached_height(0, 80, 1);
    buf.set_cached_height(1, 80, 2);
    buf.append_assistant_delta("more");
    assert_eq!(
        buf.cached_height(0, 80),
        Some(1),
        "user block height must survive an unrelated assistant delta"
    );
    assert_eq!(
        buf.cached_height(1, 80),
        Some(2),
        "inside the throttle window the stale height is served"
    );

    // Once the window lapses the same query misses and the renderer
    // rebuilds just the growing block.
    buf.stream_dirty_since = Some(Instant::now().checked_sub(STREAM_REPARSE_THROTTLE).unwrap());
    assert_eq!(
        buf.cached_height(0, 80),
        Some(1),
        "only the growing block is forced to rebuild"
    );
    assert_eq!(
        buf.cached_height(1, 80),
        None,
        "the assistant block that just grew must rebuild after the window"
    );
}

/// The text of the last block, which is a reply.
fn reply(buf: &Buffer) -> &str {
    match buf.blocks().last().map(Arc::as_ref) {
        Some(Block::Assistant { text, .. }) => text,
        other => panic!("expected a reply, got {other:?}"),
    }
}

#[test]
fn a_burst_of_a_reply_is_shown_in_steps_and_its_end_shows_the_rest() {
    let mut buf = Buffer::new();
    let start = Instant::now();
    let at = |step: u32| start + kage_client::reply::STEP * step;
    buf.start_attempt("m1");
    buf.stream_assistant_delta(&"a".repeat(20), start);
    assert_eq!(reply(&buf).len(), 20, "slow text is shown as it arrives");

    buf.stream_assistant_delta(&"b".repeat(400), at(1));
    assert_eq!(reply(&buf).len(), 120, "a quarter of a long backlog");
    assert!(!buf.show_more(at(1)), "one step at a time");
    assert_eq!(buf.show_more_at(), Some(at(2)));
    let mut shown = Vec::new();
    for step in 2..7 {
        buf.show_more(at(step));
        shown.push(reply(&buf).len());
    }
    assert_eq!(shown, [195, 251, 293, 324, 354], "then the steady pace");

    buf.end_attempt("m1");
    assert_eq!(reply(&buf).len(), 420);
    assert_eq!(buf.show_more_at(), None);
}

#[test]
fn a_reply_that_streamed_out_of_sight_is_shown_whole() {
    let mut buf = Buffer::new();
    let start = Instant::now();
    buf.start_attempt("m1");
    buf.stream_assistant_delta(&"a".repeat(2000), start);
    buf.show_more(start + Duration::from_secs(5));
    assert_eq!(reply(&buf).len(), 2000);
}

#[test]
fn push_tool_result_invalidates_paired_call_height() {
    let mut buf = Buffer::new();
    buf.push_tool_call("c1", "read", json!({"path": "summary"}));
    buf.set_cached_height(0, 80, 4);
    assert_eq!(buf.cached_height(0, 80), Some(4));
    buf.push_tool_result("c1", "ok", false);
    assert_eq!(
        buf.cached_height(0, 80),
        None,
        "the call's pre-merge height is wrong once a result arrives"
    );
}

#[test]
fn toggle_fold_invalidates_both_halves_of_pair() {
    let mut buf = Buffer::new();
    buf.push_tool_call("c1", "read", json!({"path": "summary"}));
    buf.push_tool_result("c1", "body", false);
    // After push_tool_result, the call's height was already
    // invalidated; reseat a value to verify toggle invalidates.
    buf.set_cached_height(0, 80, 5);
    buf.set_cached_height(1, 80, 7);
    buf.toggle_fold(0);
    assert_eq!(buf.cached_height(0, 80), None);
    assert_eq!(buf.cached_height(1, 80), None);
}

#[test]
fn clear_drops_height_cache() {
    let mut buf = Buffer::new();
    buf.push_user("hi");
    buf.set_cached_height(0, 80, 1);
    buf.clear();
    assert_eq!(buf.cached_height(0, 80), None);
}

#[test]
fn user_block_line_count_matches_text() {
    let mut buf = Buffer::new();
    buf.push_user("hello\nworld");
    assert_eq!(buf.total_lines(), 2);
}

#[test]
fn streaming_assistant_reassembles_deltas() {
    let mut buf = Buffer::new();
    buf.append_assistant_delta("hello ");
    buf.append_assistant_delta("world");
    assert_eq!(buf.blocks().len(), 1);
    match buf.blocks()[0].as_ref() {
        Block::Assistant { text, live } => {
            assert_eq!(text, "hello world");
            assert!(*live);
        }
        other => panic!("expected assistant, got {other:?}"),
    }
}

#[test]
fn finish_streaming_marks_last_block_inert() {
    let mut buf = Buffer::new();
    buf.append_assistant_delta("done");
    buf.finish_streaming();
    match buf.blocks()[0].as_ref() {
        Block::Assistant { live, .. } => assert!(!*live),
        _ => panic!(),
    }
    // A subsequent delta after finish should start a fresh block.
    buf.append_assistant_delta("next turn");
    assert_eq!(buf.blocks().len(), 2);
}

#[test]
fn tool_call_starts_folded_then_toggles() {
    let mut buf = Buffer::new();
    buf.push_tool_call("c1", "shell", json!({"command": "ls"}));
    assert_eq!(buf.total_lines(), 1, "folded contributes header line only");
    assert!(buf.toggle_fold(0));
    assert!(buf.total_lines() > 1, "unfolded shows body lines");
}

#[test]
fn upsert_tool_call_refreshes_in_place_without_duplicates() {
    let mut buf = Buffer::new();
    buf.upsert_tool_call("c1", "write", json!({"path": "a"}));
    buf.upsert_tool_call("c1", "write", json!({"path": "a.rs", "content": "x"}));
    let calls: Vec<&Block> = buf
        .blocks()
        .iter()
        .filter(|b| matches!(b.as_ref(), Block::ToolCall { .. }))
        .map(Arc::as_ref)
        .collect();
    assert_eq!(calls.len(), 1, "same call_id must not duplicate the block");
    match calls[0] {
        Block::ToolCall {
            name,
            input_summary,
            input,
            ..
        } => {
            assert_eq!(name, "write");
            assert_eq!(input_summary, "a.rs");
            assert_eq!(**input, json!({"path": "a.rs", "content": "x"}));
        }
        other => panic!("expected ToolCall, got {other:?}"),
    }
}

#[test]
fn upsert_tool_call_appends_distinct_ids() {
    let mut buf = Buffer::new();
    buf.upsert_tool_call("c1", "shell", json!({"command": "ls"}));
    buf.upsert_tool_call("c2", "read", json!({}));
    let calls = buf
        .blocks()
        .iter()
        .filter(|b| matches!(b.as_ref(), Block::ToolCall { .. }))
        .count();
    assert_eq!(calls, 2);
}

#[test]
fn tool_result_inherits_name_from_matching_call() {
    let mut buf = Buffer::new();
    buf.push_tool_call("c1", "shell", json!({"command": "ls"}));
    buf.push_tool_result("c1", "file1\nfile2\n", false);
    match buf.blocks()[1].as_ref() {
        Block::ToolResult { name, .. } => assert_eq!(name, "shell"),
        other => panic!("expected ToolResult, got {other:?}"),
    }
}

#[test]
fn tool_result_without_matching_call_has_empty_name() {
    let mut buf = Buffer::new();
    buf.push_tool_result("orphan", "x", false);
    match buf.blocks()[0].as_ref() {
        Block::ToolResult { name, .. } => assert_eq!(name, ""),
        _ => panic!(),
    }
}

#[test]
fn fold_on_user_block_is_a_no_op() {
    let mut buf = Buffer::new();
    buf.push_user("hi");
    assert!(!buf.toggle_fold(0));
}

#[test]
fn set_all_folded_only_touches_foldable_blocks() {
    let mut buf = Buffer::new();
    buf.push_user("hi");
    buf.append_assistant_delta("ok");
    buf.push_tool_call("c1", "shell", json!({}));
    buf.set_all_folded(false);
    assert_eq!(buf.total_lines(), 1 + 1 + 1 + 1);
}

#[test]
fn set_scroll_does_not_cap_at_logical_total_lines() {
    let mut buf = Buffer::new();
    buf.push_user("a\nb\nc");
    // The model does not clamp; the renderer will, since only it
    // knows how many visual rows the wrapped paragraph occupies.
    buf.set_scroll(99);
    assert_eq!(buf.scroll(), Some(99));
}

#[test]
fn thinking_streams_separately_from_assistant() {
    let mut buf = Buffer::new();
    buf.append_thinking_delta("let me think");
    buf.append_assistant_delta("ok");
    buf.append_thinking_delta(" more");
    assert_eq!(buf.blocks().len(), 3);
    if let Block::Thinking { text, .. } = buf.blocks()[2].as_ref() {
        assert_eq!(text, " more");
    } else {
        panic!("expected fresh thinking after assistant");
    }
}

#[test]
fn selecting_walks_the_blocks_that_open_and_ends_past_the_newest() {
    let mut buf = Buffer::new();
    buf.push_user("hi");
    buf.push_tool_call("c1", "read", json!({"path": "a.rs"}));
    buf.push_tool_result("c1", "out", false);
    buf.append_assistant_delta("ok");
    buf.finish_streaming();
    buf.push_tool_call("c2", "read", json!({"path": "b.rs"}));
    buf.append_assistant_delta("done");
    buf.finish_streaming();
    buf.close_turn(None, 72_000, chrono::Local::now());

    assert!(buf.focus_prev());
    assert_eq!(buf.focus(), Some(4), "it begins with the newest");
    assert!(buf.focus_prev());
    assert_eq!(buf.focus(), Some(1));
    assert!(!buf.focus_prev());
    assert!(buf.focus_next());
    assert_eq!(buf.focus(), Some(4));
    assert!(!buf.is_following(), "new output leaves the selection alone");
    assert!(buf.focus_next());
    assert_eq!(buf.focus(), None);
    assert!(buf.is_following());
}

#[test]
fn set_focus_only_rejects_out_of_range() {
    let mut buf = Buffer::new();
    buf.push_user("hi");
    buf.push_tool_call("c1", "ls", json!({"path": "."}));
    buf.set_focus(Some(0));
    assert_eq!(buf.focus(), Some(0));
    buf.set_focus(Some(1));
    assert_eq!(buf.focus(), Some(1));
    buf.set_focus(Some(99));
    assert_eq!(buf.focus(), None);
}

#[test]
fn clear_and_take_reset_focus_so_render_cannot_index_stale() {
    let mut buf = Buffer::new();
    buf.push_user("hi");
    buf.push_tool_call("c1", "ls", json!({"path": "."}));
    buf.set_focus(Some(1));
    buf.clear();
    assert_eq!(buf.focus(), None);
    assert_eq!(buf.effective_focus(), None);

    buf.push_user("back");
    buf.set_focus(Some(0));
    let blocks = buf.take();
    assert_eq!(blocks.len(), 1);
    assert_eq!(buf.focus(), None);
    assert_eq!(buf.effective_focus(), None);
}

#[test]
fn block_text_returns_raw_markdown_source_not_render() {
    let mut buf = Buffer::new();
    buf.push_user("hi");
    buf.append_assistant_delta("# Title\n\n```rust\nfn x() {}\n```");
    assert_eq!(buf.block_text(0).as_deref(), Some("hi"));
    assert_eq!(
        buf.block_text(1).as_deref(),
        Some("# Title\n\n```rust\nfn x() {}\n```"),
        "yank gets the verbatim markdown, fences and all"
    );
    assert_eq!(buf.block_text(99), None);
}

#[test]
fn fresh_buffer_is_following() {
    let buf = Buffer::new();
    assert!(buf.is_following());
    assert_eq!(buf.scroll(), None);
}

#[test]
fn append_does_not_disturb_user_scroll_position() {
    let mut buf = Buffer::new();
    buf.push_user("aa\nbb\ncc");
    buf.set_scroll(2);
    assert!(!buf.is_following());
    buf.append_assistant_delta("hi\nthere\nyou");
    assert_eq!(buf.scroll(), Some(2));
    assert!(!buf.is_following());
}

#[test]
fn follow_re_arms_and_pin_at_top_is_not_following() {
    let mut buf = Buffer::new();
    buf.push_user("aa\nbb\ncc");
    buf.set_scroll(2);
    buf.follow();
    assert!(buf.is_following());
    // Pinning at row 0 is a genuine top pin on a buffer taller than
    // the viewport; only the renderer's clamp turns a bottom pin
    // back into follow.
    buf.set_scroll(0);
    assert_eq!(buf.scroll(), Some(0));
    assert!(!buf.is_following());
}

#[test]
fn take_returns_blocks_and_resets_scroll() {
    let mut buf = Buffer::new();
    buf.push_user("a");
    buf.set_scroll(1);
    let taken = buf.take();
    assert_eq!(taken.len(), 1);
    assert_eq!(buf.scroll(), None);
    assert!(buf.is_following());
    assert!(buf.blocks().is_empty());
}

#[test]
fn merge_render_state_copies_renderer_state_and_keeps_appends() {
    let mut live = Buffer::new();
    live.push_user("hello");
    let mut snap = live.clone();
    snap.set_scroll(7);
    snap.set_cached_height(0, 80, 3);
    snap.set_cached_render_lines(0, 80, Arc::new(Vec::new()));
    snap.set_last_drawn_focus(Some(0));
    snap.set_last_block_screen_rows(vec![(0, 1, 4)]);
    live.push_user("world");
    live.merge_render_state(&snap);
    assert_eq!(live.scroll(), Some(7));
    assert_eq!(live.cached_height(0, 80), Some(3));
    assert_eq!(live.cached_height(1, 80), None);
    assert_eq!(live.last_drawn_focus(), Some(0));
    assert_eq!(live.block_at_screen_row(2), Some(0));
    assert_eq!(live.blocks().len(), 2);
}

/// A tool call that starts running while a frame is drawn: the frame
/// rendered it queued, and handing those lines back would keep it
/// queued until the next invalidation, which for a long command is its
/// end.
#[test]
fn merge_render_state_keeps_caches_invalidated_mid_draw() {
    let mut live = Buffer::new();
    live.push_tool_call("c1", "shell", json!({"command": "sleep 8"}));
    live.set_tool_phase("c1", ToolPhase::Queued);
    let mut snap = live.clone();
    snap.set_cached_height(0, 80, 1);
    snap.set_cached_render_lines(0, 80, Arc::new(Vec::new()));
    snap.set_scroll(3);
    live.set_tool_phase("c1", ToolPhase::Running);
    live.merge_render_state(&snap);
    assert_eq!(
        live.cached_height(0, 80),
        None,
        "the queued render is not handed back"
    );
    assert!(live.cached_render_lines(0, 80).is_none());
    assert_eq!(
        live.scroll(),
        Some(3),
        "the rest of the render state still is"
    );

    live.set_tool_phase("c1", ToolPhase::Done);
    let mut next = live.clone();
    next.set_cached_height(0, 80, 1);
    live.merge_render_state(&next);
    assert_eq!(
        live.cached_height(0, 80),
        Some(1),
        "a quiet draw hands its caches back"
    );
}

/// A draw that rebuilt a streaming reply consumed its pending edits,
/// but when its caches stay behind the live buffer must keep the
/// pending flag, or its old lines would be served as current.
#[test]
fn merge_render_state_keeps_pending_stream_edits_with_the_caches() {
    let mut live = Buffer::new();
    live.push_tool_call("c1", "shell", json!({"command": "sleep 8"}));
    live.set_tool_phase("c1", ToolPhase::Queued);
    live.append_assistant_delta("hello");
    live.set_cached_render_lines(1, 80, Arc::new(vec![Line::from("hello")]));
    live.append_assistant_delta(" world");
    assert!(live.stream_edits_pending());
    let mut snap = live.clone();
    snap.set_cached_render_lines(1, 80, Arc::new(vec![Line::from("hello world")]));
    assert!(!snap.stream_edits_pending());
    live.set_tool_phase("c1", ToolPhase::Running);
    live.merge_render_state(&snap);
    assert!(
        live.stream_edits_pending(),
        "the reply's old lines still need their reparse"
    );
}

/// Moving focus re-renders the old and new blocks on the snapshot.
/// Those caches carry the new emphasis and must reach the live buffer,
/// or the next fresh clone paints the highlight on the old block.
#[test]
fn merge_render_state_keeps_caches_rebuilt_for_a_focus_move() {
    let mut live = Buffer::new();
    live.push_user("a");
    live.push_user("b");
    live.set_cached_render_lines(0, 80, Arc::new(vec![Line::from("a")]));
    let mut snap = live.clone();
    snap.refocus_caches(0);
    snap.refocus_caches(1);
    snap.set_cached_render_lines(0, 80, Arc::new(vec![Line::from("A")]));
    snap.set_cached_render_lines(1, 80, Arc::new(vec![Line::from("B")]));
    snap.set_last_drawn_focus(Some(1));
    live.merge_render_state(&snap);
    assert_eq!(
        live.cached_render_lines(0, 80).unwrap()[0],
        Line::from("A"),
        "the unfocused render is handed back"
    );
    assert_eq!(live.cached_render_lines(1, 80).unwrap()[0], Line::from("B"));
    assert_eq!(live.last_drawn_focus(), Some(1));
}

/// A delta that lands while a frame is drawn: the snapshot rendered
/// the reply without it, so the reply keeps its pending reparse while
/// the other blocks still take the snapshot's caches.
#[test]
fn merge_render_state_keeps_the_streaming_block_when_a_delta_lands_mid_draw() {
    let mut live = Buffer::new();
    live.push_user("q");
    live.append_assistant_delta("hello");
    live.append_assistant_delta(" world");
    let mut snap = live.clone();
    snap.set_cached_render_lines(0, 80, Arc::new(vec![Line::from("q")]));
    snap.set_cached_render_lines(1, 80, Arc::new(vec![Line::from("hello world")]));
    assert!(!snap.stream_edits_pending());
    live.append_assistant_delta("!");
    live.merge_render_state(&snap);
    assert_eq!(live.cached_render_lines(0, 80).unwrap()[0], Line::from("q"));
    assert!(
        live.stream_edits_pending(),
        "the reply still needs the reparse that shows the new delta"
    );
    assert_ne!(
        live.cached_render_lines(1, 80).map(|l| l[0].clone()),
        Some(Line::from("hello world")),
        "the pre-delta render is not handed back"
    );
}

#[test]
fn merge_render_state_skips_when_live_has_fewer_blocks() {
    let mut live = Buffer::new();
    live.push_user("a");
    let mut snap = Buffer::new();
    snap.push_user("a");
    snap.push_user("b");
    snap.set_scroll(4);
    live.merge_render_state(&snap);
    assert_eq!(live.scroll(), None);
    assert_eq!(live.blocks().len(), 1);
}

#[test]
fn merge_render_state_skips_across_an_epoch_change() {
    let mut live = Buffer::new();
    live.push_user("a");
    live.push_user("b");
    let mut snap = live.clone();
    snap.set_cached_height(0, 80, 9);
    snap.set_scroll(4);

    live.clear();
    live.push_user("c");
    live.push_user("d");
    live.set_cached_height(0, 80, 2);
    live.merge_render_state(&snap);
    assert_eq!(live.cached_height(0, 80), Some(2));
    assert_eq!(live.scroll(), None);
}

/// The renderer re-arms follow on the snapshot when a bottom pin
/// clamps to the bottom. The live buffer must take that too, or it
/// keeps the history paging exemption and never trims blocks again.
#[test]
fn merge_render_state_re_arms_the_block_cap_when_the_draw_followed() {
    let mut live = Buffer::new();
    live.push_user("newest");
    live.set_scroll(0);
    let mut older = Buffer::new();
    older.push_user("older");
    live.prepend_blocks(older.take());
    assert!(!live.is_following(), "the prepend pinned the viewport");

    let mut snap = live.clone();
    snap.follow();
    live.merge_render_state(&snap);
    assert!(live.is_following());

    for n in 0..MAX_BLOCKS {
        live.push_user(format!("m{n}"));
    }
    assert!(
        live.trim_scrollback() > 0,
        "the block cap applies again once the viewport follows"
    );
}

/// Push `n` tool call/result pairs with ids `c{start}` onward.
fn push_tool_pairs(buf: &mut Buffer, start: usize, n: usize) {
    for i in start..start + n {
        let id = format!("c{i}");
        buf.push_tool_call(&id, "shell", json!({"command": "ls"}));
        buf.push_tool_result_with_duration(&id, "out", false, None);
    }
}

#[test]
fn a_duplicated_call_id_leaves_the_second_result_selectable() {
    let mut buf = Buffer::new();
    buf.push_tool_call("A", "shell", json!({"command": "ls"}));
    buf.push_tool_result("A", "first out", false);
    buf.push_tool_result("A", "needle second out", false);
    buf.tool_topology();

    assert!(
        !buf.is_selectable(1),
        "the paired result still hides behind its call"
    );
    assert!(
        buf.is_selectable(2),
        "a standalone second result of a reused id stays selectable"
    );
    assert_eq!(buf.match_indices("needle"), vec![2]);
}

#[test]
fn standalone_result_selectable_even_before_the_topology_cache_exists() {
    let mut buf = Buffer::new();
    buf.push_tool_call("A", "shell", json!({"command": "ls"}));
    buf.push_tool_result("A", "first", false);
    buf.push_tool_result("A", "second needle", false);

    assert_eq!(buf.next_match(0, "needle"), Some(2));
    assert_eq!(buf.prev_match(3, "needle"), Some(2));
    assert!(!buf.is_selectable(1));
}

#[test]
fn tool_topology_tracks_new_pairs_at_the_block_cap() {
    let mut buf = Buffer::new();
    push_tool_pairs(&mut buf, 0, MAX_BLOCKS / 2);
    assert_eq!(buf.tool_topology().result_of_call.get(&0), Some(&1));

    push_tool_pairs(&mut buf, MAX_BLOCKS / 2, 1);
    assert_eq!(buf.trim_scrollback(), 2);
    assert_eq!(buf.blocks().len(), MAX_BLOCKS);

    let topo = buf.tool_topology();
    assert_eq!(
        topo.result_of_call.get(&(MAX_BLOCKS - 2)),
        Some(&(MAX_BLOCKS - 1))
    );
    assert_eq!(
        topo.call_idx_for_result.get(&(MAX_BLOCKS - 1)),
        Some(&(MAX_BLOCKS - 2))
    );
    assert_eq!(topo.result_of_call.len(), MAX_BLOCKS / 2);
}

#[test]
fn tool_topology_rebuilds_after_clear_to_the_same_length() {
    let mut buf = Buffer::new();
    push_tool_pairs(&mut buf, 0, 2);
    assert_eq!(buf.tool_topology().result_of_call.get(&0), Some(&1));

    buf.clear();
    buf.push_user("next");
    push_tool_pairs(&mut buf, 10, 1);
    buf.push_user("again");
    let topo = buf.tool_topology();
    assert_eq!(topo.result_of_call.get(&1), Some(&2));
    assert!(!topo.result_of_call.contains_key(&0));
}

/// Live assistant block with renderer caches primed for the stale
/// reuse tests.
fn throttled_stream_fixture() -> Buffer {
    let mut buf = Buffer::new();
    buf.append_assistant_delta("hello world");
    buf.set_cached_height(0, 80, 3);
    buf.set_cached_render_lines(0, 80, Arc::new(vec![Line::from("hello world")]));
    buf
}

#[test]
fn streaming_delta_keeps_caches_inside_throttle_window() {
    let mut buf = throttled_stream_fixture();
    let v0 = buf.version();
    buf.append_assistant_delta(" and more");

    // Stale lines are served instead of forcing a re-parse, and the
    // version still moves so the render loop wakes up.
    assert_eq!(buf.cached_height(0, 80), Some(3));
    assert!(buf.cached_render_lines(0, 80).is_some());
    assert!(buf.stream_edits_pending());
    assert_ne!(buf.version(), v0);

    // A block pushed after the stream finishes it and drops the stale
    // render, since only the last block's throttled cache is refreshed.
    buf.push_user("done");
    assert_eq!(buf.cached_height(0, 80), None);
    assert!(buf.cached_render_lines(0, 80).is_none());
    assert!(matches!(
        buf.blocks()[0].as_ref(),
        Block::Assistant { live: false, .. }
    ));
}

#[test]
fn a_tool_call_after_streamed_text_finishes_the_text() {
    let mut buf = throttled_stream_fixture();
    buf.append_assistant_delta(" and the rest");
    buf.push_tool_call("c1", "read", json!({"path": "a.rs"}));
    buf.push_tool_call("c2", "read", json!({"path": "b.rs"}));
    buf.finish_streaming();
    assert!(matches!(
        buf.blocks()[0].as_ref(),
        Block::Assistant { text, live: false } if text == "hello world and the rest"
    ));
    assert!(buf.cached_render_lines(0, 80).is_none());
    assert!(!buf.stream_edits_pending());
}

#[test]
fn streaming_reparse_forces_rebuild_after_window_expires() {
    let mut buf = throttled_stream_fixture();
    buf.append_assistant_delta(" and more");
    buf.stream_dirty_since = Some(Instant::now().checked_sub(STREAM_REPARSE_THROTTLE).unwrap());

    assert_eq!(buf.cached_height(0, 80), None);
    assert!(buf.cached_render_lines(0, 80).is_none());

    // Storing a fresh rebuild consumes the pending flag.
    buf.set_cached_render_lines(0, 80, Arc::new(vec![Line::from("rebuilt")]));
    assert!(!buf.stream_edits_pending());
    assert!(buf.cached_render_lines(0, 80).is_some());
}

#[test]
fn a_pending_stream_edit_reports_when_its_reparse_is_due() {
    let mut buf = throttled_stream_fixture();
    assert_eq!(buf.stream_reparse_at(), None);
    let before = Instant::now();
    buf.append_assistant_delta(" and more");
    let due = buf.stream_reparse_at().expect("a reparse is pending");
    assert!(due >= before + STREAM_REPARSE_THROTTLE);
    assert!(due <= Instant::now() + STREAM_REPARSE_THROTTLE);
    buf.append_assistant_delta(" still more");
    assert_eq!(
        buf.stream_reparse_at(),
        Some(due),
        "later deltas keep the deadline"
    );
    buf.set_cached_render_lines(0, 80, Arc::new(vec![Line::from("rebuilt")]));
    assert_eq!(buf.stream_reparse_at(), None);
}

#[test]
fn a_height_rebuild_after_the_window_drops_the_stale_lines() {
    let mut buf = throttled_stream_fixture();
    buf.append_assistant_delta(" and more");
    buf.stream_dirty_since = Some(Instant::now().checked_sub(STREAM_REPARSE_THROTTLE).unwrap());
    assert_eq!(buf.cached_height(0, 80), None);
    buf.set_cached_height(0, 80, 1);
    assert!(!buf.stream_edits_pending());
    assert!(
        buf.cached_render_lines(0, 80).is_none(),
        "the lines built before the delta must not be served"
    );
}

#[test]
fn finish_streaming_invalidates_and_clears_throttle() {
    let mut buf = throttled_stream_fixture();
    buf.append_assistant_delta(" tail");
    buf.finish_streaming();

    assert!(!buf.stream_edits_pending());
    assert_eq!(buf.cached_height(0, 80), None);

    // After finish, a new delta still throttles (a fresh live block).
    buf.append_assistant_delta("reopened");
    assert!(buf.stream_edits_pending());
    assert_eq!(buf.cached_height(0, 80), None);
}

#[test]
fn merge_render_state_carries_throttle_flag() {
    let mut live = Buffer::new();
    live.append_assistant_delta("hello");
    let mut snap = live.clone();
    snap.set_cached_height(0, 80, 2);
    snap.set_cached_render_lines(0, 80, Arc::new(vec![Line::from("hello")]));
    assert!(!snap.stream_edits_pending());
    assert!(live.stream_edits_pending());
    live.merge_render_state(&snap);
    assert!(!live.stream_edits_pending());
    assert_eq!(live.cached_height(0, 80), Some(2));
}

#[test]
fn compact_drops_oldest_and_keeps_pairs_together() {
    let mut buf = Buffer::new();
    buf.push_user("1");
    buf.push_user("2");
    buf.push_user("3");
    buf.push_tool_call("A", "shell", json!({"command": "ls"}));
    buf.push_tool_result("A", "out", false);
    buf.begin_thinking();
    buf.append_thinking_delta("hmm");
    buf.push_tool_call("B", "shell", json!({"command": "ls"}));
    buf.push_tool_result("B", "out", false);
    buf.push_user("4");
    buf.push_user("5");
    assert_eq!(buf.blocks().len(), 10);

    assert_eq!(buf.compact_to(4), 6);
    assert_eq!(buf.blocks().len(), 4);
    assert!(
        matches!(buf.blocks()[0].as_ref(), Block::ToolCall { call_id, .. } if call_id == "B"),
        "the frontier lands on the surviving call, not its oldest filler"
    );
    assert!(
        matches!(buf.blocks()[1].as_ref(), Block::ToolResult { call_id, .. } if call_id == "B")
    );
}

#[test]
fn compact_frontier_extends_past_orphaned_results() {
    let mut buf = Buffer::new();
    buf.push_user("0");
    buf.push_tool_call("A", "shell", json!({"command": "ls"}));
    buf.begin_thinking();
    buf.append_thinking_delta("thinking");
    buf.push_tool_result("A", "out", false);
    for i in 0..4 {
        buf.push_user(format!("filler{i}"));
    }

    // The naive frontier is 3, which would leave result A rendering
    // as a composite without its call half (stuck "running"). The
    // frontier slides past the orphaned result so the pair drops
    // whole, even though that lands under the cap.
    assert_eq!(buf.compact_to(5), 4);
    assert_eq!(buf.blocks().len(), 4);
    assert!(
        matches!(buf.blocks()[0].as_ref(), Block::User { text } if text == "filler0"),
        "the orphaned call/result pair is gone entirely"
    );
}

#[test]
fn compact_shifts_focus_and_drops_stale_focus() {
    let mut buf = Buffer::new();
    for i in 0..5 {
        buf.push_user(format!("m{i}"));
    }
    buf.set_focus(Some(3));
    assert_eq!(buf.compact_to(3), 2);
    assert_eq!(
        buf.focus(),
        Some(1),
        "surviving focus shifts by the drop count"
    );

    buf.set_focus(Some(0));
    assert_eq!(buf.compact_to(2), 1);
    assert_eq!(
        buf.focus(),
        None,
        "focus pointing at a dropped block clears"
    );
}

#[test]
fn compact_renumbers_renderer_row_caches() {
    let mut buf = Buffer::new();
    for i in 0..4 {
        buf.push_user(format!("m{i}"));
    }
    buf.set_last_block_screen_rows(vec![(0, 5, 8), (1, 8, 12), (2, 12, 20), (3, 20, 24)]);
    buf.set_last_block_virtual_rows(vec![(0, 0, 4), (1, 4, 9), (2, 9, 15), (3, 15, 21)]);

    assert_eq!(buf.compact_to(2), 2);
    assert_eq!(buf.block_at_screen_row(12), Some(0));
    assert_eq!(buf.screen_top_of(1), Some(20));
    assert_eq!(buf.block_at_screen_row(11), None, "dropped rows are gone");
    assert_eq!(buf.block_virtual_rows(0), Some((9, 15)));
    assert_eq!(buf.block_virtual_rows(1), Some((15, 21)));
    assert_eq!(buf.block_virtual_rows(2), None);
}

#[test]
fn compact_shifts_a_pinned_scroll_anchor() {
    let mut buf = Buffer::new();
    for i in 0..4 {
        buf.push_user(format!("m{i}"));
    }
    for idx in 0..4 {
        buf.set_cached_height(idx, 80, 1);
    }
    // Pin at m2's top: m0 and m1 occupy two virtual rows each (one
    // wrapped row + one separator), so m2 starts at row 4.
    buf.set_scroll(4);

    assert_eq!(buf.compact_to(2), 2);
    assert_eq!(
        buf.scroll(),
        Some(0),
        "the anchor tracks m2 as it slides to the top"
    );

    // A following viewport is untouched by compaction.
    let mut buf = Buffer::new();
    for i in 0..4 {
        buf.push_user(format!("m{i}"));
    }
    assert_eq!(buf.compact_to(2), 2);
    assert!(buf.is_following());
}

#[test]
fn prepend_shifts_a_pinned_scroll_anchor_by_the_new_rows() {
    let mut buf = Buffer::new();
    buf.push_user("new0");
    buf.push_user("new1");
    let mut older = Buffer::new();
    older.push_user("old0");
    older.push_user("old1");
    let added = older.total_lines();
    buf.set_scroll(0);

    buf.prepend_blocks(older.take());

    assert_eq!(buf.blocks().len(), 4);
    assert_eq!(buf.total_lines(), added + 2);
    assert_eq!(
        buf.scroll(),
        Some(added + 2),
        "the new blocks and their separators push the old content down"
    );
    assert!(matches!(buf.blocks()[0].as_ref(), Block::User { text } if text == "old0"));
    assert!(matches!(buf.blocks()[3].as_ref(), Block::User { text } if text == "new1"));

    let mut following = Buffer::new();
    following.push_user("new");
    let mut older = Buffer::new();
    older.push_user("old");
    following.prepend_blocks(older.take());
    assert!(following.is_following(), "a following viewport stays put");
}

#[test]
fn paging_history_keeps_the_older_page_past_the_block_cap() {
    let mut buf = Buffer::new();
    buf.set_cap_overrides(4, usize::MAX);
    for i in 0..4 {
        buf.push_user(format!("live {i}"));
    }
    buf.set_scroll(0);
    let mut older = Buffer::new();
    for i in 0..2 {
        older.push_user(format!("older {i}"));
    }
    buf.prepend_blocks(older.take());

    assert_eq!(buf.blocks().len(), 6);
    assert_eq!(
        buf.trim_scrollback(),
        0,
        "a loaded history page stays in the scrollback"
    );
    assert!(matches!(
        buf.blocks()[0].as_ref(),
        Block::User { text } if text == "older 0"
    ));

    buf.follow();
    assert!(
        buf.trim_scrollback() > 0,
        "following the newest output restores the cap"
    );
    assert_eq!(buf.blocks().len(), 4);
}

#[test]
fn trimming_a_history_page_moves_the_cursor_to_the_page_it_kept() {
    let mut buf = Buffer::new();
    buf.set_cap_overrides(4, usize::MAX);
    for i in 0..4 {
        buf.push_user(format!("live {i}"));
    }
    buf.set_scroll(0);
    buf.seed_history(Some(100), None);
    let mut older = Buffer::new();
    for i in 0..2 {
        older.push_user(format!("older {i}"));
    }
    let blocks = older.take();
    let count = blocks.len();
    buf.prepend_blocks(blocks);
    buf.note_history_page(count, Some(90));
    assert_eq!(buf.history_cursor(), Some(90));
    assert_eq!(
        buf.trim_scrollback(),
        0,
        "a page read at the top stays past the cap"
    );

    buf.follow();
    assert!(buf.trim_scrollback() >= count);
    assert_eq!(buf.blocks().len(), 4);
    assert_eq!(
        buf.history_cursor(),
        Some(100),
        "the next page ends at the opening window, so the dropped page is fetched again"
    );
}

#[test]
fn trimming_one_page_leaves_the_cursor_at_the_next_page() {
    let mut buf = Buffer::new();
    buf.set_cap_overrides(6, usize::MAX);
    for i in 0..4 {
        buf.push_user(format!("live {i}"));
    }
    buf.set_scroll(0);
    buf.seed_history(Some(100), None);
    for (start, text) in [(90, "p1"), (80, "p2")] {
        let mut page = Buffer::new();
        for i in 0..2 {
            page.push_user(format!("{text} {i}"));
        }
        let blocks = page.take();
        let count = blocks.len();
        buf.prepend_blocks(blocks);
        buf.note_history_page(count, Some(start));
    }
    assert_eq!(buf.history_cursor(), Some(80));

    buf.follow();
    assert_eq!(buf.trim_scrollback(), 2, "only the oldest page is dropped");
    assert_eq!(buf.blocks().len(), 6);
    assert_eq!(
        buf.history_cursor(),
        Some(90),
        "the next request fetches the page just dropped, not the one before it"
    );
}

#[test]
fn dropping_the_opening_window_moves_the_cursor_to_its_end() {
    let mut buf = Buffer::new();
    buf.set_cap_overrides(8, usize::MAX);
    for i in 0..4 {
        buf.push_user(format!("window {i}"));
    }
    buf.seed_history(Some(100), Some(104));
    for i in 0..4 {
        buf.push_user(format!("live {i}"));
    }
    assert_eq!(
        buf.trim_scrollback(),
        0,
        "the window and the live output still fit"
    );

    buf.push_user("live 4");
    assert!(buf.trim_scrollback() > 0);
    assert_eq!(
        buf.blocks().len(),
        5,
        "the whole window drops and the live output stays"
    );
    assert!(
        buf.blocks().iter().all(
            |block| matches!(block.as_ref(), Block::User { text } if text.starts_with("live"))
        ),
        "no block of the dropped window survives"
    );
    assert_eq!(
        buf.history_cursor(),
        Some(104),
        "the next page starts where the dropped window ended, not where it began"
    );
}

#[test]
fn two_prepends_before_a_draw_compose_one_anchor() {
    let mut buf = Buffer::new();
    buf.push_user("new");
    buf.set_scroll(0);
    let mut first = Buffer::new();
    first.push_user("old1");
    buf.prepend_blocks(first.take());
    let mut second = Buffer::new();
    second.push_user("old2");
    buf.prepend_blocks(second.take());

    assert_eq!(
        buf.take_prepend_anchor(),
        Some((2, 0)),
        "the anchor follows the content that was already shown"
    );
}

#[test]
fn compact_counts_every_block_the_frontier_skips() {
    let mut buf = Buffer::new();
    buf.push_user("start");
    buf.push_tool_call("A", "shell", json!({"command": "ls"}));
    buf.push_tool_call("B", "shell", json!({"command": "x".repeat(4096)}));
    buf.push_tool_result("A", "out".repeat(512), false);
    buf.push_user("keep0");
    buf.push_user("keep1");
    let survivors: usize = buf.blocks()[4..].iter().map(|b| b.text_bytes()).sum();

    assert_eq!(buf.compact_to(4), 4);
    assert_eq!(buf.blocks().len(), 2);
    assert_eq!(
        buf.total_text_bytes, survivors,
        "the skipped middle block must be counted as dropped"
    );
}

#[test]
fn compact_counts_skipped_blocks_across_two_jumps_in_one_pass() {
    let mut buf = Buffer::new();
    buf.push_tool_call("A", "shell", json!({"command": "ls"}));
    buf.push_tool_call("B", "shell", json!({"command": "ls"}));
    buf.push_custom("kage:notify", "junk1", false);
    buf.push_tool_result("A", "outA", false);
    buf.push_custom("kage:notify", "junk2", false);
    buf.push_tool_result("B", "outB", false);
    buf.push_user("keep0");
    buf.push_user("keep1");
    buf.push_user("keep2");
    let survivors: usize = buf.blocks()[6..].iter().map(|b| b.text_bytes()).sum();

    assert_eq!(buf.compact_to(3), 6);
    assert_eq!(buf.blocks().len(), 3);
    assert_eq!(
        buf.total_text_bytes, survivors,
        "both dangling results and the block between the jumps drop"
    );
    assert_eq!(buf.trim_scrollback(), 0, "accounting is exact afterwards");
}

#[test]
fn trim_scrollback_keeps_call_result_pairs_intact_under_the_byte_cap() {
    let mut buf = Buffer::new();
    let blob = "x".repeat(2 * 1024 * 1024);
    for i in 0..40 {
        let id = format!("c{i}");
        buf.push_tool_call(&id, "shell", json!({"command": "ls"}));
        buf.push_tool_result(&id, "out", false);
        buf.push_custom("kage:notify", blob.clone(), false);
    }
    assert!(buf.total_text_bytes > MAX_BYTES, "the cap must bind");

    let dropped = buf.trim_scrollback();
    assert_eq!(dropped + buf.blocks().len(), 120);
    assert!(buf.total_text_bytes <= MAX_BYTES);
    assert_eq!(
        buf.blocks().len() % 3,
        0,
        "whole triples drop, never a bare half"
    );
    let topo = buf.tool_topology();
    let blocks = buf.blocks();
    let mut pairs = topo
        .result_of_call
        .iter()
        .map(|(call, result)| (*call, *result))
        .collect::<Vec<_>>();
    pairs.sort_unstable();
    assert_eq!(pairs.len(), blocks.len() / 3, "every call keeps its result");
    for (n, (call, result)) in pairs.iter().enumerate() {
        assert_eq!(call % 3, 0, "pair {n} kept its blob slot aligned");
        assert_eq!(*result, call + 1, "pair {n} stayed adjacent");
        assert!(topo.consumed_results.contains(result));
    }
    assert!(
        matches!(blocks[0].as_ref(), Block::ToolCall { call_id, .. } if *call_id == format!("c{}", 40 - blocks.len() / 3)),
        "the oldest pairs dropped whole"
    );
}

#[test]
fn trim_scrollback_extends_the_frontier_past_a_dangling_result_once() {
    let mut buf = Buffer::new();
    buf.push_tool_call("A", "shell", json!({"command": "ls"}));
    buf.begin_assistant();
    let chunk = "x".repeat(2 * 1024 * 1024);
    for _ in 0..30 {
        buf.append_assistant_delta(&chunk);
    }
    buf.push_tool_result("A", "out", false);
    let blob = "y".repeat(1024 * 1024);
    for _ in 0..20 {
        buf.push_custom("kage:notify", blob.clone(), false);
    }

    let dropped = buf.trim_scrollback();
    assert!(dropped >= 3, "the dangling result drops with its call");
    let expected: usize = buf.blocks().iter().map(|b| b.text_bytes()).sum();
    assert_eq!(buf.total_text_bytes, expected);
    assert!(
        buf.blocks()
            .iter()
            .all(|b| !matches!(b.as_ref(), Block::ToolResult { call_id, .. } if call_id == "A")),
        "no orphaned result survives without its call"
    );
}

#[test]
fn trim_scrollback_is_a_noop_under_the_cap() {
    let mut buf = Buffer::new();
    buf.push_user("a");
    buf.push_user("b");
    let v = buf.version();
    assert_eq!(buf.trim_scrollback(), 0);
    assert_eq!(
        buf.version(),
        v,
        "a no-op compaction must not bump the version"
    );
}

#[test]
fn trim_scrollback_enforces_the_block_cap() {
    let mut buf = Buffer::new();
    let extra = 8;
    for i in 0..MAX_BLOCKS + extra {
        buf.push_user(format!("m{i}"));
    }
    assert_eq!(buf.trim_scrollback(), extra);
    assert_eq!(buf.blocks().len(), MAX_BLOCKS);
    assert!(
        matches!(buf.blocks()[0].as_ref(), Block::User { text } if text == "m8"),
        "oldest blocks are the ones dropped"
    );
    assert!(
        matches!(buf.blocks()[MAX_BLOCKS - 1].as_ref(), Block::User { text } if *text == format!("m{}", MAX_BLOCKS + extra - 1)),
        "newest block survives"
    );
}

#[test]
fn a_huge_tool_output_is_truncated_at_push_time() {
    let mut buf = Buffer::new();
    buf.push_tool_call("c1", "shell", json!({"command": "dump"}));
    let output = format!("{}\n{}", "x".repeat(200 * 1024), "y".repeat(200 * 1024));
    buf.push_tool_result("c1", output, false);
    let Block::ToolResult { output, .. } = buf.blocks()[1].as_ref() else {
        panic!("expected a tool result");
    };
    assert!(output.len() < 80 * 1024 + 100, "{}", output.len());
    assert!(output.starts_with('x'), "the head is kept");
    assert!(output.ends_with('y'), "the tail is kept");
    assert!(output.contains("bytes elided"));
}

#[test]
fn the_byte_cap_compacts_oldest_blocks_first() {
    // Small caps installed so the test holds kilobytes, not the
    // production 48 MiB.
    let mut buf = Buffer::new();
    buf.set_cap_overrides(512, 4 * 1024);
    let blob = "x".repeat(1024);
    for _ in 0..8 {
        buf.push_custom("kage:notify", blob.clone(), false);
    }
    assert_eq!(buf.total_text_bytes, 8 * 1024);
    assert!(buf.trim_scrollback() > 0);
    assert!(
        buf.total_text_bytes <= 4 * 1024,
        "{} bytes kept",
        buf.total_text_bytes
    );
    assert!(buf.blocks().len() < 8);
    assert!(
        matches!(buf.blocks().last().map(Arc::as_ref), Some(Block::Custom { text, .. }) if text.len() == blob.len()),
        "the newest block survives"
    );
    assert_eq!(buf.trim_scrollback(), 0, "a second trim is a no-op");
}

#[test]
fn streamed_deltas_count_toward_the_byte_cap() {
    let mut buf = Buffer::new();
    buf.set_cap_overrides(512, 3 * 1024);
    let chunk = "x".repeat(1024);
    buf.push_user("start");
    buf.begin_assistant();
    for _ in 0..5 {
        buf.append_assistant_delta(&chunk);
    }
    assert_eq!(buf.total_text_bytes, 5 * 1024 + "start".len());
    buf.trim_scrollback();
    assert_eq!(
        buf.blocks().len(),
        1,
        "older blocks compact away before the live one"
    );
    assert_eq!(buf.total_text_bytes, 5 * 1024);
    assert!(matches!(
        buf.blocks()[0].as_ref(),
        Block::Assistant { live: true, .. }
    ));
}

#[test]
fn a_single_oversized_block_survives_the_byte_cap() {
    let mut buf = Buffer::new();
    buf.set_cap_overrides(512, 1024);
    buf.push_user("x".repeat(4096));
    buf.trim_scrollback();
    assert_eq!(buf.blocks().len(), 1, "the newest block is never dropped");
    assert!(buf.total_text_bytes > 1024 && buf.total_text_bytes < MAX_BYTES);
}

#[test]
fn clone_shares_block_payloads_until_a_mutation_unshares_one() {
    let mut buf = Buffer::new();
    buf.append_assistant_delta("hello");
    let snapshot = buf.clone();
    assert!(
        buf.blocks().iter().all(|b| Arc::strong_count(b) == 2),
        "a clone must share every block instead of copying its text"
    );
    assert_eq!(Arc::strong_count(&snapshot.blocks()[0]), 2);

    buf.append_assistant_delta(" world");
    assert_eq!(
        Arc::strong_count(&buf.blocks()[0]),
        1,
        "make_mut replaced the shared handle with a private clone"
    );
    assert_eq!(
        Arc::strong_count(&snapshot.blocks()[0]),
        1,
        "the snapshot keeps the original block alive"
    );
    assert!(
        matches!(
            snapshot.blocks()[0].as_ref(),
            Block::Assistant { text, .. } if text == "hello"
        ),
        "the snapshot's text is untouched by the write"
    );
    assert!(matches!(
        buf.blocks()[0].as_ref(),
        Block::Assistant { text, .. } if text == "hello world"
    ));
}

#[test]
fn jump_targets_lists_messages_with_labels_not_thinking() {
    let mut buf = Buffer::new();
    buf.push_user("hello there");
    buf.begin_thinking();
    buf.append_thinking_delta("secret thoughts");
    buf.begin_assistant();
    buf.append_assistant_delta("the answer\nsecond line");
    buf.push_tool_call("c1", "shell", json!({"command": "ls"}));
    buf.push_tool_result_with_duration("c1", "ok", false, None);

    let targets = buf.jump_targets(80);
    let labels: Vec<&str> = targets.iter().map(|(_, l)| l.as_str()).collect();
    assert_eq!(
        labels,
        vec!["you: hello there", "the answer", "Ran ls"],
        "thinking and consumed results are skipped"
    );
    assert_eq!(targets[0].0, 0);
    assert_eq!(targets[1].0, 2);
    assert_eq!(targets[2].0, 3);
}

#[test]
fn jump_targets_drop_markdown_and_welcome_notices() {
    let mut buf = Buffer::new();
    buf.push_custom("kage:help", "welcome to kage", false);
    buf.push_custom("kage:notify", "Interrupted", false);
    buf.append_assistant_delta("**Done**: see `main.rs`");
    buf.finish_streaming();
    let labels: Vec<String> = buf.jump_targets(80).into_iter().map(|(_, l)| l).collect();
    assert_eq!(labels, ["Done: see main.rs"]);
}

#[test]
fn jump_targets_truncate_and_skip_empty() {
    let mut buf = Buffer::new();
    buf.push_user(format!("x{}", "y".repeat(200)));
    buf.begin_assistant();
    buf.append_assistant_delta("");

    let targets = buf.jump_targets(20);
    assert_eq!(targets.len(), 1, "empty labels are skipped");
    assert_eq!(targets[0].1.chars().count(), 20);
    assert!(targets[0].1.ends_with("..."));
}

#[test]
fn focus_moves_bump_the_version() {
    let mut buf = Buffer::new();
    buf.push_user("q");
    buf.push_thinking("t", None);
    buf.push_tool_call("c1", "shell", json!({"command": "ls"}));
    buf.push_tool_result_with_duration("c1", "out", false, None);
    buf.append_assistant_delta("a");
    buf.finish_streaming();

    let moves = [
        Buffer::focus_prev,
        Buffer::focus_prev,
        Buffer::focus_next,
        Buffer::leave_focus,
    ];
    for step in moves {
        let v = buf.version();
        assert!(step(&mut buf));
        assert_ne!(buf.version(), v, "a focus move must repaint");
    }
}

#[test]
fn the_first_fold_acts_on_the_last_foldable_block() {
    let mut buf = Buffer::new();
    buf.push_user("q");
    buf.push_tool_call("c1", "shell", json!({"command": "ls"}));
    buf.push_tool_result_with_duration("c1", "out", false, None);
    buf.append_assistant_delta("done");
    buf.finish_streaming();
    assert_eq!(buf.effective_focus(), Some(3));
    assert_eq!(buf.fold_target(), Some(1));
    buf.close_turn(None, 72_000, chrono::Local::now());
    assert_eq!(buf.fold_target(), Some(1), "one line has nothing to fold");
    buf.set_focus(Some(0));
    assert_eq!(buf.fold_target(), Some(0));
}

#[test]
fn compact_shift_counts_flush_tool_rows() {
    let mut buf = Buffer::new();
    for id in ["a", "b"] {
        buf.push_tool_call(id, "shell", json!({"command": "true"}));
        buf.push_tool_result(id, "exit: 0", false);
    }
    buf.push_user("next");
    for idx in [0, 2] {
        buf.set_cached_height(idx, 80, 2);
    }
    buf.set_cached_height(4, 80, 1);
    // The second call sits flush under the first, so its body row is
    // virtual row 3.
    buf.set_scroll(3);

    assert_eq!(buf.compact_to(3), 2);
    assert_eq!(buf.scroll(), Some(1));
}

#[test]
fn settle_run_tools_finishes_unconfirmed_calls_but_leaves_asks() {
    let mut buf = Buffer::new();
    buf.push_tool_call("c1", "read", json!({"path": "a"}));
    buf.set_tool_phase("c1", ToolPhase::Queued);
    buf.push_tool_call("c2", "shell", json!({"command": "ls"}));
    buf.set_tool_phase("c2", ToolPhase::Running);
    buf.push_tool_call("c3", "write", json!({"path": "b"}));
    buf.set_tool_phase("c3", ToolPhase::Waiting);
    buf.push_tool_call("c4", "edit", json!({"path": "c"}));
    buf.push_tool_result("c4", "ok", false);

    buf.settle_run_tools();
    let phase = |buf: &Buffer, id: &str| {
        buf.blocks()
            .iter()
            .find_map(|block| match block.as_ref() {
                Block::ToolCall { call_id, phase, .. } if call_id == id => Some(*phase),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(phase(&buf, "c1"), ToolPhase::Done);
    assert_eq!(phase(&buf, "c2"), ToolPhase::Done);
    assert_eq!(
        phase(&buf, "c3"),
        ToolPhase::Waiting,
        "a permission-gated row is not called done"
    );
    assert_eq!(phase(&buf, "c4"), ToolPhase::Done);

    buf.interrupt_running_tools();
    assert_eq!(phase(&buf, "c3"), ToolPhase::Interrupted);
    assert_eq!(phase(&buf, "c4"), ToolPhase::Done);
}

#[test]
fn attempt_rollback_reindexes_trimmed_blocks_and_invalidates_render_state() {
    let mut buf = Buffer::new();
    buf.push_user("old prompt");
    buf.append_assistant_delta("complete");
    buf.finish_streaming();
    buf.start_attempt("failed");
    buf.append_thinking_delta("provisional thinking");
    buf.push_custom("kage:notify", "keep notice", false);
    buf.append_assistant_delta("provisional answer");
    buf.push_provider_media("provisional image");
    buf.upsert_tool_call("reused", "read", json!({"path": "bad"}));
    assert_eq!(buf.compact_to(5), 2);
    for index in 0..buf.blocks.len() {
        buf.set_cached_height(index, 80, 2);
    }
    buf.set_focus(Some(4));
    buf.set_scroll(3);
    buf.set_last_block_screen_rows(vec![(4, 1, 3)]);
    let stale = buf.clone();
    let epoch = buf.epoch;
    let version = buf.version();
    buf.discard_attempt(Some("failed"));
    assert!(buf.epoch > epoch);
    assert!(buf.version() > version);
    assert_eq!(buf.blocks.len(), 1);
    assert!(matches!(buf.blocks[0].as_ref(), Block::Custom { text, .. } if text == "keep notice"));
    assert_eq!(buf.total_text_bytes, "keep notice".len());
    assert_eq!(buf.scroll(), Some(0));
    assert_eq!(buf.focus(), None);
    assert_eq!(buf.block_at_screen_row(1), None);
    assert_eq!(buf.block_heights.len(), 1);
    assert_eq!(buf.block_render_lines.len(), 1);
    buf.merge_render_state(&stale);
    assert_eq!(buf.cached_height(0, 80), None);
    buf.start_attempt("next");
    buf.upsert_tool_call("reused", "read", json!({"path": "good"}));
    assert_eq!(buf.tool_phase("reused"), Some(ToolPhase::Streaming));
    assert_eq!(
        buf.total_text_bytes,
        buf.blocks
            .iter()
            .map(|block| block.text_bytes())
            .sum::<usize>()
    );
}

#[test]
fn attempt_boundaries_keep_reused_ids_and_display_endings_provisional() {
    let mut buf = Buffer::new();
    buf.start_attempt("same");
    buf.append_assistant_delta("complete");
    buf.upsert_tool_call("call", "read", json!({"path": "old"}));
    buf.end_attempt("same");
    buf.start_attempt("same");
    buf.append_assistant_delta("discard");
    buf.upsert_tool_call("call", "read", json!({"path": "new"}));
    buf.end_attempt("display-only");
    buf.discard_attempt(Some("unrelated"));
    assert_eq!(buf.blocks.len(), 4);
    buf.discard_attempt(Some("same"));
    assert_eq!(buf.blocks.len(), 2);
    assert!(matches!(buf.blocks[0].as_ref(), Block::Assistant { text, .. } if text == "complete"));
    assert!(
        matches!(buf.blocks[1].as_ref(), Block::ToolCall { input, .. } if input["path"] == "old")
    );
    buf.start_attempt("third");
    buf.append_assistant_delta("third");
    buf.start_attempt("fourth");
    buf.append_assistant_delta("fourth");
    buf.discard_attempt(None);
    assert_eq!(buf.blocks.len(), 3);
    assert!(matches!(buf.blocks[2].as_ref(), Block::Assistant { text, .. } if text == "third"));
}

#[test]
fn attempt_rollback_preserves_executed_tools_and_user_media() {
    let mut buf = Buffer::new();
    buf.start_attempt("attempt");
    buf.push_tool_call("running", "shell", json!({}));
    buf.set_tool_phase("running", ToolPhase::Running);
    buf.push_tool_call("finished", "shell", json!({}));
    buf.push_tool_result("finished", "result", false);
    buf.push_user("steered prompt");
    buf.push_custom("kage:image", "user image", false);
    buf.push_provider_media("provider image");
    buf.discard_attempt(None);
    assert_eq!(buf.blocks.len(), 5);
    assert_eq!(buf.tool_phase("running"), Some(ToolPhase::Running));
    assert!(matches!(buf.blocks[4].as_ref(), Block::Custom { text, .. } if text == "user image"));
}

#[test]
fn attempt_rollback_preserves_surviving_focus_without_requesting_a_scroll() {
    let mut buf = Buffer::new();
    buf.start_attempt("failed");
    buf.append_assistant_delta("discard");
    buf.push_custom("kage:notify", "keep", false);
    buf.set_focus(Some(1));
    buf.last_user_focus = Some(1);
    buf.last_drawn_focus = Some(1);
    buf.set_cached_height(0, 80, 2);
    buf.set_cached_height(1, 80, 2);
    buf.set_scroll(3);
    buf.discard_attempt(None);
    assert_eq!(buf.focus(), Some(0));
    assert_eq!(buf.last_user_focus, Some(0));
    assert_eq!(buf.last_drawn_focus, Some(0));
    assert_eq!(buf.scroll(), Some(0));
}

#[test]
fn a_closed_turn_names_its_time_and_the_files_it_changed() {
    let closing = |buf: &Buffer| match buf.blocks().last().map(AsRef::as_ref) {
        Some(Block::Turn { text, .. }) => Some(text.clone()),
        _ => None,
    };
    let mut buf = Buffer::new();
    let write = |buf: &mut Buffer, id: &str, path: &str, failed: bool| {
        let input = json!({"path": path, "content": "one\ntwo\n"});
        buf.push_tool_call(id, "write", input);
        buf.push_tool_result(id, "done", failed);
    };
    buf.push_user("a");
    write(&mut buf, "w0", "before.rs", false);
    buf.push_user("b");
    let at = |text: &str| {
        let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
        naive.and_local_timezone(chrono::Local).unwrap()
    };
    let past = at("2026-03-04 16:32");
    buf.close_turn(None, 12_000, past);
    assert_eq!(closing(&buf), None, "a short turn without changes");

    write(&mut buf, "w1", "a.rs", false);
    write(&mut buf, "w2", "a.rs", false);
    write(&mut buf, "w3", "b.rs", true);
    buf.close_turn(None, 72_000, past);
    assert_eq!(
        closing(&buf).as_deref(),
        Some("Worked for 1m 12s \u{b7} done 2026-03-04 16:32 \u{b7} 1 file +4 -0"),
        "earlier turns and failed calls do not count"
    );

    buf.push_user("c");
    let now = chrono::Local::now();
    buf.close_turn(None, 35_000, now);
    let done = now.format("Worked for 35s \u{b7} done %H:%M").to_string();
    assert_eq!(closing(&buf), Some(done), "today needs no date");
}

#[test]
fn a_field_gives_a_short_turn_its_line_where_the_turn_ended() {
    let field = |name: &str, text: &str| TurnField {
        package: "demo".to_owned(),
        name: name.to_owned(),
        text: text.to_owned(),
    };
    let lines = |buf: &Buffer| -> Vec<(usize, String)> {
        let blocks = buf.blocks().iter().enumerate();
        blocks
            .filter(|(_, block)| matches!(block.as_ref(), Block::Turn { .. }))
            .map(|(at, _)| (at, buf.block_text(at).unwrap()))
            .collect()
    };
    let at = chrono::Local::now();
    let done = at.format("done %H:%M").to_string();
    let mut buf = Buffer::new();
    buf.push_user("a");
    buf.close_turn(Some("t1".to_owned()), 2_000, at);
    assert_eq!(lines(&buf), []);

    buf.push_user("b");
    buf.set_focus(Some(1));
    buf.set_turn_field("t1", field("speed", "98 t/s"));
    let first = format!("Worked for 2s \u{b7} {done} \u{b7} 98 t/s");
    assert_eq!(lines(&buf), [(1, first.clone())]);
    assert_eq!(buf.focus(), Some(2), "the selection stays on its block");

    buf.close_turn(Some("t2".to_owned()), 3_000, at);
    buf.set_turn_field("t2", field("speed", "50 t/s"));
    let second = format!("Worked for 3s \u{b7} {done} \u{b7} 50 t/s");
    assert_eq!(lines(&buf), [(1, first), (3, second)]);

    buf.set_turn_field("t1", field("speed", "99 t/s"));
    buf.set_turn_field("t1", field("cost", "$0.01"));
    buf.set_turn_field("t1", field("speed", ""));
    let first = format!("Worked for 2s \u{b7} {done} \u{b7} $0.01");
    assert_eq!(lines(&buf)[0], (1, first));

    buf.push_user("c");
    buf.close_turn(Some("t3".to_owned()), 4_000, at);
    let older = Block::User {
        text: "0".to_owned(),
    };
    buf.prepend_blocks(vec![Arc::new(older)]);
    buf.push_user("d");
    buf.set_turn_field("t3", field("speed", "7 t/s"));
    let third = format!("Worked for 4s \u{b7} {done} \u{b7} 7 t/s");
    assert_eq!(lines(&buf)[2], (6, third), "an older page moves its place");
}

#[test]
fn a_large_diff_turns_pages_and_starts_over_when_folded() {
    let mut buf = Buffer::new();
    let new = "line\n".repeat(3000);
    buf.push_tool_call(
        "c1",
        "edit",
        json!({"path": "f", "old_str": "x", "new_str": new}),
    );
    buf.annotate_edits(|_| None);
    buf.push_tool_result("c1", "edited", false);
    buf.annotate_edits(|_| None);
    let page = |buf: &Buffer| match buf.blocks()[0].as_ref() {
        Block::ToolCall { diff_page, .. } => *diff_page,
        _ => unreachable!(),
    };
    assert!(!buf.turn_diff_page(1), "a folded diff has no pages");
    buf.toggle_fold(0);
    assert!(!buf.turn_diff_page(-1));
    assert!(buf.turn_diff_page(1));
    assert_eq!((page(&buf), buf.effective_focus()), (1, Some(0)));
    for _ in 0..10 {
        buf.turn_diff_page(1);
    }
    assert_eq!(page(&buf), 6);
    buf.toggle_fold(0);
    buf.toggle_fold(0);
    assert_eq!(page(&buf), 0);
}
