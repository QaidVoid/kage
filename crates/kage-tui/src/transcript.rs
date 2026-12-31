//! The plain-text transcript printed after the TUI exits.

use kage_core::sync::read;
use std::sync::Arc;

use ratatui::text::Line;

use crate::buffer::{Block, Buffer, gap_between};
use crate::view::widget::CardSize;
use crate::view::{DECORATION_MARKER, Emphasis, build_block_lines, registry};

/// How much of the conversation [`render`] prints, per the
/// `transcript_on_exit` option.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranscriptScope {
    /// Every block.
    Full,
    /// From the last user prompt on.
    Last,
    /// Nothing.
    None,
}

impl TranscriptScope {
    /// Parse a `transcript_on_exit` value: `full`, `last` or `none`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "last" => Some(Self::Last),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// Render `buffer` as plain text `width` columns wide, as the
/// conversation pane paints it without focus: folds and tool rows
/// read as they did on screen, while bands, rules and padding are
/// dropped and trailing spaces trimmed. User prompts start with `> `,
/// marked rows with their mark, and blocks are spaced as on screen. `Last` with no user
/// prompt, and `None`, render nothing.
#[must_use]
/// Renders the transcript text for `buffer` at `width`. Uses the
/// buffer's cached tool topology so the exit summary shares the
/// grouping the live view built, instead of rebuilding it.
pub fn render(buffer: &mut Buffer, width: u16, scope: TranscriptScope) -> String {
    buffer.set_cards(CardSize::Full);
    let topology = buffer.tool_topology();
    let blocks = buffer.blocks();
    let start = match scope {
        TranscriptScope::Full => 0,
        TranscriptScope::Last => {
            match blocks
                .iter()
                .rposition(|b| matches!(b.as_ref(), Block::User { .. }))
            {
                Some(idx) => idx,
                None => return String::new(),
            }
        }
        TranscriptScope::None => return String::new(),
    };
    let registry = read(registry::global());
    let mut out: Vec<String> = Vec::new();
    let mut above: Option<&Arc<Block>> = None;
    for (idx, block) in blocks.iter().enumerate().skip(start) {
        if topology.is_hidden(idx) {
            continue;
        }
        let lines = build_block_lines(buffer, idx, width, &topology, Emphasis::None, &registry);
        let mut rows: Vec<String> = lines.iter().map(plain_text).collect();
        let first = rows.iter().position(|row| !row.is_empty());
        let last = rows.iter().rposition(|row| !row.is_empty());
        let (Some(first), Some(last)) = (first, last) else {
            continue;
        };
        rows.truncate(last + 1);
        rows.drain(..first);
        let mark = match block.as_ref() {
            Block::User { .. } => Some(">".to_owned()),
            _ => mark_of(&lines[first]),
        };
        if let Some(mark) = mark {
            for (i, row) in rows.iter_mut().enumerate().filter(|(_, r)| !r.is_empty()) {
                row.insert_str(
                    0,
                    &if i == 0 {
                        format!("{mark} ")
                    } else {
                        "  ".into()
                    },
                );
            }
        }
        if let Some(above) = above {
            out.extend(std::iter::repeat_n(
                String::new(),
                gap_between(above, block),
            ));
        }
        above = Some(block);
        out.extend(rows);
    }
    out.join("\n")
}

/// The mark in the gutter of `line`, the first row of a block.
fn mark_of(line: &Line<'_>) -> Option<String> {
    let mark: String = line
        .spans
        .iter()
        .take_while(|span| span.style.add_modifier.contains(DECORATION_MARKER))
        .map(|span| span.content.trim())
        .collect();
    (!mark.is_empty()).then_some(mark)
}

/// The text of `line` without its decoration spans, terminal
/// controls, or trailing spaces.
fn plain_text(line: &Line<'_>) -> String {
    let raw: String = line
        .spans
        .iter()
        .filter(|span| {
            !line
                .style
                .patch(span.style)
                .add_modifier
                .contains(DECORATION_MARKER)
        })
        .map(|span| span.content.as_ref())
        .collect();
    let mut text = strip_controls(&raw);
    text.truncate(text.trim_end().len());
    text
}

/// Remove terminal control sequences and non-printing controls from
/// `text`, keeping newlines and tabs. CSI, OSC, DCS, SOS, PM and APC
/// sequences are consumed whole so their payload cannot leak into the
/// printed transcript.
fn strip_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => skip_escape(&mut chars),
            '\n' | '\t' => out.push(c),
            '\u{80}'..='\u{9f}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Consume one escape sequence, leaving the iterator after its final
/// byte. A lone ESC is dropped.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => {
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        }
        Some(']' | 'P' | 'X' | '^' | '_') => skip_string_sequence(chars),
        Some('(' | ')' | '*' | '+' | '#' | '%') => {
            chars.next();
        }
        Some(_) | None => {}
    }
}

/// Consume an OSC or other string sequence up to BEL or ST.
fn skip_string_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{7}' => break,
            '\u{1b}' => {
                if chars.peek() == Some(&'\\') {
                    chars.next();
                }
                break;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Buffer {
        let mut buf = Buffer::new();
        buf.push_custom("kage:error", "config: bad key", false);
        buf.push_user("first question");
        buf.append_assistant_delta("First answer.");
        buf.finish_streaming();
        buf.push_tool_call("c1", "shell", serde_json::json!({ "command": "echo hi" }));
        buf.push_tool_result_with_duration("c1", "hi", false, Some(1200));
        buf.push_user("second question\nwith two lines");
        buf.append_assistant_delta("Second answer.");
        buf.finish_streaming();
        buf
    }

    #[test]
    fn full_prints_every_block_without_decoration() {
        let text = render(&mut fixture(), 60, TranscriptScope::Full);
        assert_eq!(
            text,
            "\u{2717} config: bad key\n\
             \n\
             > first question\n\
             \n\
             First answer.\n\
             \n\
             \u{2713} Ran echo hi                                       1.2s\n  hi\n\
             \n\
             > second question\n  with two lines\n\
             \n\
             Second answer."
        );
        assert!(!text.contains(['\u{258e}', '\u{258c}']), "{text:?}");
        assert!(text.lines().all(|l| l.trim_end() == l), "{text:?}");
    }

    #[test]
    fn a_folded_group_renders_one_explored_block() {
        let mut buf = Buffer::new();
        for (id, file) in [("c1", "a"), ("c2", "b"), ("c3", "c")] {
            buf.push_tool_call(id, "read", serde_json::json!({ "path": file }));
            buf.push_tool_result_with_duration(id, "x", false, Some(1000));
        }
        buf.append_assistant_delta("Done.");
        buf.finish_streaming();
        let text = render(&mut buf, 60, TranscriptScope::Full);
        assert!(text.contains("Explored"), "{text:?}");
        assert!(text.contains("Read a, b, c"), "{text:?}");
        assert!(text.contains("Done."), "{text:?}");
    }

    #[test]
    fn last_starts_at_the_last_user_block() {
        let text = render(&mut fixture(), 60, TranscriptScope::Last);
        assert_eq!(
            text,
            "> second question\n  with two lines\n\nSecond answer."
        );
    }

    #[test]
    fn last_without_a_prompt_and_none_print_nothing() {
        let mut buf = Buffer::new();
        buf.push_custom("kage:error", "config: bad key", false);
        assert_eq!(render(&mut buf, 60, TranscriptScope::Last), "");
        assert_eq!(render(&mut fixture(), 60, TranscriptScope::None), "");
    }

    #[test]
    fn consecutive_tool_rows_sit_flush() {
        let mut buf = Buffer::new();
        buf.push_tool_call("c1", "shell", serde_json::json!({ "command": "true" }));
        buf.push_tool_result_with_duration("c1", "", false, Some(1000));
        buf.push_tool_call("c2", "shell", serde_json::json!({ "command": "false" }));
        buf.push_tool_result_with_duration("c2", "", false, Some(1000));
        buf.append_assistant_delta("Done.");
        buf.finish_streaming();
        let text = render(&mut buf, 40, TranscriptScope::Full);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text:?}");
        assert!(lines[0].contains("Ran true"), "{text:?}");
        assert!(lines[1].contains("Ran false"), "{text:?}");
        assert_eq!(&lines[2..], ["", "Done."], "{text:?}");
    }

    #[test]
    fn long_lines_wrap_at_the_width() {
        let mut buf = Buffer::new();
        buf.append_assistant_delta("one two three four five six seven eight");
        buf.finish_streaming();
        let text = render(&mut buf, 20, TranscriptScope::Full);
        assert!(text.lines().count() > 1, "{text:?}");
        assert!(text.lines().all(|l| l.len() <= 20), "{text:?}");
    }

    #[test]
    fn transcript_strips_terminal_controls_and_keeps_ordinary_text() {
        let mut buf = Buffer::new();
        buf.push_custom(
            "kage:error",
            "before\u{1b}]52;c;Y2xpcGJvYXJk\u{7}after",
            false,
        );
        buf.push_user("prompt\u{1b}[2Jwith csi\rtext");
        buf.append_assistant_delta("answer\u{1b}Pdcs payload\u{1b}\\kept\u{7}");
        buf.finish_streaming();
        let text = render(&mut buf, 80, TranscriptScope::Full);
        assert!(text.contains("beforeafter"), "{text:?}");
        assert!(text.contains("promptwith csitext"), "{text:?}");
        assert!(text.contains("answerkept"), "{text:?}");
        assert!(
            !text
                .chars()
                .any(|c| c == '\u{1b}' || c == '\u{7}' || c == '\r'),
            "{text:?}"
        );
    }

    #[test]
    fn scope_parses_the_option_values() {
        assert_eq!(TranscriptScope::parse("full"), Some(TranscriptScope::Full));
        assert_eq!(TranscriptScope::parse("last"), Some(TranscriptScope::Last));
        assert_eq!(TranscriptScope::parse("none"), Some(TranscriptScope::None));
        assert_eq!(TranscriptScope::parse("all"), None);
    }
}
