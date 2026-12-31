//! `ToolPairBlockWidget`: per-block renderer for a paired tool call
//! and its result (the merged tool row the user sees in the buffer).

use std::sync::Arc;

use ratatui::text::Line;
use serde_json::Value;

use super::tool_view::ToolPhase;
use super::widget::{BlockWidget, RenderCtx};
use super::{ToolRow, tool_row_lines};
use crate::buffer::Block;
use kage_core::diff::EditDiff;

/// Renders one [`Block::ToolCall`] paired with its matching
/// [`Block::ToolResult`] as a finished tool row: state bullet, verb,
/// target, duration and a body chosen by the tool's kind. An
/// interrupted call shows the last progress it streamed, or the
/// result's cancellation text when nothing streamed.
///
/// Unpaired tool calls (still running) and unpaired tool results stay
/// on the standalone widgets.
#[derive(Clone, Debug)]
pub struct ToolPairBlockWidget {
    name: String,
    input: Arc<Value>,
    phase: ToolPhase,
    folded: bool,
    output: String,
    duration_ms: Option<u64>,
    diff: Option<Arc<EditDiff>>,
    diff_page: usize,
}

impl ToolPairBlockWidget {
    /// Construct a widget from a paired call and result. `from_pair`
    /// verifies the pair itself: both blocks must be the right variant
    /// and carry the same call id, else `None`.
    #[must_use]
    pub fn from_pair(call: &Block, result: &Block) -> Option<Self> {
        let Block::ToolCall {
            call_id,
            name,
            input,
            phase,
            folded,
            progress,
            diff,
            diff_page,
            ..
        } = call
        else {
            return None;
        };
        let Block::ToolResult {
            call_id: result_id,
            output,
            duration_ms,
            ..
        } = result
        else {
            return None;
        };
        if call_id != result_id {
            return None;
        }
        Some(Self {
            name: name.clone(),
            input: Arc::clone(input),
            phase: *phase,
            folded: *folded,
            output: if *phase == ToolPhase::Interrupted && !progress.is_empty() {
                progress.clone()
            } else {
                output.clone()
            },
            duration_ms: *duration_ms,
            diff: diff.clone(),
            diff_page: *diff_page,
        })
    }
}

impl BlockWidget for ToolPairBlockWidget {
    fn lines(&self, width: u16, ctx: &RenderCtx<'_>) -> Vec<Line<'static>> {
        let row = ToolRow {
            name: &self.name,
            input: &self.input,
            phase: self.phase,
            folded: self.folded,
            elapsed_ms: self.duration_ms,
            output: &self.output,
            diff: self.diff.as_deref(),
            diff_page: self.diff_page,
            cards: ctx.cards,
        };
        tool_row_lines(&row, width, ctx.emphasis)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::buffer::Buffer;
    use crate::theme::Theme;
    use crate::view::testutil;

    fn widget(
        name: &str,
        input: Value,
        output: &str,
        is_error: bool,
        folded: bool,
    ) -> Vec<Line<'static>> {
        let mut buf = Buffer::new();
        buf.push_tool_call("c1", name, input);
        buf.push_tool_result_with_duration("c1", output, is_error, Some(4900));
        if !folded {
            buf.toggle_fold(0);
        }
        let w = ToolPairBlockWidget::from_pair(&buf.blocks()[0], &buf.blocks()[1]).unwrap();
        w.lines(80, &testutil::ctx(&Theme::default()))
    }

    fn rows(name: &str, input: Value, output: &str, is_error: bool) -> Vec<String> {
        testutil::aligned_rows(&widget(name, input, output, is_error, true))
    }

    #[test]
    fn from_pair_rejects_non_tool_blocks() {
        let user = Block::User { text: "hi".into() };
        assert!(ToolPairBlockWidget::from_pair(&user, &user).is_none());
    }

    #[test]
    fn from_pair_verifies_the_call_ids() {
        let mut buf = Buffer::new();
        buf.push_tool_call("c1", "read", json!({"path": "a"}));
        buf.push_tool_call("c2", "read", json!({"path": "b"}));
        buf.push_tool_result("c2", "b", false);
        let blocks = buf.blocks();
        assert!(ToolPairBlockWidget::from_pair(&blocks[0], &blocks[2]).is_none());
        let paired = ToolPairBlockWidget::from_pair(&blocks[1], &blocks[2]).unwrap();
        let rows = testutil::aligned_rows(&paired.lines(80, &testutil::ctx(&Theme::default())));
        assert!(rows[0].contains("Read b"), "{rows:?}");
    }

    #[test]
    fn an_interrupted_pair_shows_the_cancellation_text_without_progress() {
        let mut buf = Buffer::new();
        buf.push_tool_call("c1", "shell", json!({"command": "seq 8"}));
        buf.push_tool_result("c1", kage_core::event::TOOL_CANCELLED_TEXT, true);
        let paired = ToolPairBlockWidget::from_pair(&buf.blocks()[0], &buf.blocks()[1]).unwrap();
        let rows = testutil::aligned_rows(&paired.lines(80, &testutil::ctx(&Theme::default())));
        assert!(
            rows.iter()
                .any(|r| r.ends_with(kage_core::event::TOOL_CANCELLED_TEXT)),
            "{rows:?}"
        );
    }

    #[test]
    fn read_row_is_one_verb_first_header_with_its_duration() {
        let rows = rows(
            "read",
            json!({"path": "README.md"}),
            "line one\nline two",
            false,
        );
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].contains("\u{25cf} Read README.md"), "{rows:?}");
        assert!(rows[0].ends_with("4.9s"), "{rows:?}");
        assert!(!rows[0].contains("line one"), "{rows:?}");
    }

    #[test]
    fn shell_rows_never_show_the_model_labels() {
        let rows = rows(
            "shell",
            json!({"command": "echo hi"}),
            "stdout:\nhi\nthere\n\nexit: 0",
            false,
        );
        assert!(rows[0].contains("Ran echo hi"), "{rows:?}");
        assert!(rows.iter().any(|r| r.ends_with("there")), "{rows:?}");
        for row in &rows {
            assert!(
                !row.contains("stdout:") && !row.contains("exit: 0"),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn folded_shell_shows_the_last_five_lines() {
        let out: Vec<String> = (1..=8).map(|i| format!("line {i}")).collect();
        let text = format!("stdout:\n{}\nexit: 0", out.join("\n"));
        let rows = rows("shell", json!({"command": "seq 8"}), &text, false);
        assert!(rows[1].ends_with("... 3 earlier lines"), "{rows:?}");
        assert!(
            rows[2].ends_with("line 4") && rows[6].ends_with("line 8"),
            "{rows:?}"
        );
    }

    #[test]
    fn failed_shell_shows_its_exit_code() {
        let rows = rows(
            "shell",
            json!({"command": "false"}),
            "stderr:\nboom\nexit: 1",
            true,
        );
        assert!(rows[0].contains("\u{2717} Ran false"), "{rows:?}");
        assert!(rows[0].ends_with("exit 1 \u{b7} 4.9s"), "{rows:?}");
        assert!(rows[1].ends_with("boom"), "{rows:?}");
    }

    #[test]
    fn unfolded_rows_wrap_the_whole_command_under_the_verb() {
        let command = "date -u --iso-8601=seconds; date; pwd; hostname; whoami; \
                       echo \"SHELL=$SHELL\"; ls -a | head -n 100; echo done";
        let input = json!({"command": command});
        let error = "io error: No such file or directory (os error 2)";
        let folded = testutil::aligned_rows(&widget("shell", input.clone(), error, true, true));
        assert_eq!(folded.len(), 2, "{folded:?}");
        assert!(folded[0].contains("..."), "{folded:?}");

        let unfolded = testutil::aligned_rows(&widget("shell", input, error, true, false));
        let header: Vec<&str> = unfolded
            .iter()
            .take_while(|r| !r.contains("io error"))
            .map(String::as_str)
            .collect();
        assert!(header.len() > 1, "{unfolded:?}");
        assert!(header[0].contains("\u{2717} Run date -u"), "{unfolded:?}");
        assert!(header[0].ends_with("4.9s"), "{unfolded:?}");
        let column = |row: &str, text: &str| {
            row.char_indices()
                .position(|(i, _)| row[i..].starts_with(text))
        };
        let text_at = column(header[0], "date").unwrap();
        for row in &header[1..] {
            let first = row.trim_start();
            assert_eq!(column(row, first), Some(text_at), "{unfolded:?}");
        }
        let joined = header
            .iter()
            .map(|r| r.trim_end_matches("4.9s").trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.ends_with(&format!("Run {command}")), "{joined:?}");
        assert!(unfolded.last().unwrap().ends_with(error), "{unfolded:?}");
    }

    #[test]
    fn unfolded_rows_keep_every_line_of_a_script() {
        let input = json!({"command": "cd x\ncargo test"});
        let folded = rows("shell", input.clone(), "(no output)\nexit: 0", false);
        assert!(folded[0].contains("Ran cd x (+1 line)"), "{folded:?}");
        let unfolded = testutil::aligned_rows(&widget(
            "shell",
            input,
            "(no output)\nexit: 0",
            false,
            false,
        ));
        assert!(unfolded[0].contains("Ran cd x"), "{unfolded:?}");
        assert!(!unfolded[0].contains("(+1 line)"), "{unfolded:?}");
        assert!(unfolded[1].ends_with("      cargo test"), "{unfolded:?}");
    }

    #[test]
    fn edit_rows_show_counts_and_the_diff() {
        let rows = rows(
            "edit",
            json!({"path": "a.rs", "old_str": "x", "new_str": "y"}),
            "edited",
            false,
        );
        assert!(rows[0].contains("Edited a.rs (+1 -1)"), "{rows:?}");
        assert!(
            rows[1].ends_with("- x") && rows[2].ends_with("+ y"),
            "{rows:?}"
        );
    }

    #[test]
    fn failed_and_denied_edits_do_not_claim_the_edit() {
        let input = json!({"path": "a.rs", "old_str": "x", "new_str": "y"});
        let failed = rows("edit", input.clone(), "`old_str` not found", true);
        assert!(failed[0].contains("\u{2717} Edit a.rs"), "{failed:?}");
        assert!(!failed[0].contains("(+1 -1)"), "{failed:?}");
        assert!(failed[1].ends_with("`old_str` not found"), "{failed:?}");

        let mut buf = Buffer::new();
        buf.push_tool_call("c1", "edit", input);
        buf.set_tool_phase("c1", ToolPhase::Denied);
        buf.push_tool_result("c1", "denied by user", true);
        let w = ToolPairBlockWidget::from_pair(&buf.blocks()[0], &buf.blocks()[1]).unwrap();
        let denied = testutil::aligned_rows(&w.lines(80, &testutil::ctx(&Theme::default())));
        assert!(denied[0].contains("\u{2298} Edit a.rs"), "{denied:?}");
        assert!(denied[0].ends_with("denied"), "{denied:?}");
        assert!(!denied[0].contains("Edited"), "{denied:?}");
    }

    #[test]
    fn a_call_the_user_changed_shows_what_ran_and_what_it_was() {
        let before = json!({"command": "rm -rf build"});
        let note = kage_core::event::edited_note(&before, &json!({"command": "ls build"}));
        let output = format!("{note}stdout:\nmain.o\n\nexit: 0");
        let rows = rows("shell", before, &output, false);
        assert!(rows[0].contains("Ran ls build"), "{rows:?}");
        assert!(
            rows[1].ends_with("You changed it from: rm -rf build"),
            "{rows:?}"
        );
        assert!(rows[2].ends_with("main.o"), "{rows:?}");
    }

    #[test]
    fn a_denied_call_shows_what_the_user_said() {
        let mut buf = Buffer::new();
        buf.push_tool_call("c1", "shell", json!({"command": "make"}));
        buf.set_tool_phase("c1", ToolPhase::Denied);
        let reason = kage_core::event::denied_with("use just");
        buf.push_tool_result("c1", format!("`shell`: {reason}"), true);
        let w = ToolPairBlockWidget::from_pair(&buf.blocks()[0], &buf.blocks()[1]).unwrap();
        let rows = testutil::aligned_rows(&w.lines(80, &testutil::ctx(&Theme::default())));
        assert!(rows[1].ends_with("You said: use just"), "{rows:?}");
    }

    #[test]
    fn unknown_tools_name_themselves_once() {
        let rows = rows("my_tool", json!({"foo": "bar"}), "done", false);
        assert!(rows[0].contains("Called my_tool foo: bar"), "{rows:?}");
        assert_eq!(rows[0].matches("my_tool").count(), 1, "{rows:?}");
        assert!(rows[1].ends_with("done"), "{rows:?}");
    }

    #[test]
    fn a_read_error_is_not_syntax_highlighted() {
        let lines = widget(
            "read",
            json!({"path": "main.rs"}),
            "fn main() { let x = 1; }",
            true,
            false,
        );
        let error_fg = crate::theme::current().tool_error_fg;
        let body = &lines[1];
        for span in body.spans.iter().filter(|s| s.content.contains("fn")) {
            assert_eq!(span.style.fg, Some(error_fg), "{body:?}");
        }
    }

    #[test]
    fn unfolded_rows_never_have_fewer_lines_than_folded() {
        let input = json!({"path": "README.md"});
        let folded = widget("read", input.clone(), "a\nb\nc", false, true);
        let unfolded = widget("read", input, "a\nb\nc", false, false);
        assert!(unfolded.len() > folded.len());
    }
}
