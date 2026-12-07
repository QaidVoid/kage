//! The detail box an expanded tool row opens: a framed well with an
//! optional head naming the file, command or page, the call's output in a
//! highlighted mono body that scrolls past [`OUTPUT_MAX_H`], and an
//! optional footer.

use std::rc::Rc;

use kage_client::ToolCallItem;
use kage_client::wire::{ToolCallContent, ToolCallStatus};
use serde_json::Value;
use smudge::core::semantics::Role;
use smudge::core::style::Edges;
use smudge::core::window::Cursor;
use smudge::markdown::{code_view, diff_view, diff_view_from_unified};
use smudge::prelude::*;
use smudge::text::{FontFamily, GenericFamily, TextStyle, current_text_style, provide_text_style};

use super::StoreCell;
use super::brand;
use super::kage_palette::{
    KAGE_DEEP, KAGE_FAINT, KAGE_HOVER, KAGE_INK, KAGE_INK_STRONG, KAGE_LINE, KAGE_MUTED,
    KAGE_SUBTLE, KAGE_WELL,
};

/// The shell output lines a detail shows before its earlier-lines footer.
pub const SHELL_TAIL: usize = 12;
/// The tallest a detail body grows before it scrolls.
pub const OUTPUT_MAX_H: f32 = 320.0;
/// The mono size of a detail body.
const DETAIL_SIZE: f32 = 12.0;
/// One mono line of a detail body.
const DETAIL_LINE: f32 = 19.0;
/// The mono body's vertical padding.
const PRE_PY: f32 = 10.0;
/// The side padding of a detail head, body and footer.
const DETAIL_PX: f32 = 12.0;
/// The tab stop a tab character expands to, since the fonts draw no tab.
const TAB_STOP: usize = 4;

/// The workbench handles a detail head's action opens through. A view
/// without them, such as a pinned agent transcript, shows no actions.
#[derive(Clone)]
pub struct ToolJumps {
    /// The store, which reads a file before the Files tab shows it.
    pub store: Rc<StoreCell>,
    /// Whether the workbench pane shows.
    pub open: RwSignal<bool>,
    /// The open workbench tab.
    pub tab: RwSignal<usize>,
    /// The call id of the selected change.
    pub selected: RwSignal<Option<String>>,
}

impl ToolJumps {
    fn show_tab(&self, tab: usize) {
        self.tab.set(tab);
        self.open.set(true);
    }
}

/// Whether a call has anything for a detail box to show.
#[must_use]
pub fn has_output(call: &ToolCallItem) -> bool {
    !diff_entries(call).is_empty() || !call.text().is_empty() || search_results(call).is_some()
}

/// Whether a running shell call already streams output, which keeps its
/// detail open as the egui transcript did.
#[must_use]
pub fn is_live_shell(call: &ToolCallItem) -> bool {
    call.title == "shell" && call.status == ToolCallStatus::InProgress && !call.text().is_empty()
}

/// The detail box of one call, under its head.
pub fn tool_output(call: &ToolCallItem, jumps: Option<&ToolJumps>) -> AnyElement {
    let path = input_str(call, "path");
    let entries = diff_entries(call);
    let output = call.text();
    let detail = if !entries.is_empty() || is_patch(call, &output) {
        let icon = if call.title == "write" {
            "file-plus"
        } else {
            "file-diff"
        };
        let review = jumps.map(|jumps| {
            let jumps = jumps.clone();
            let id = call.tool_call_id.clone();
            action("Review", move || {
                jumps.selected.set(Some(id.clone()));
                jumps.show_tab(0);
            })
        });
        let head_path = if path.is_empty() {
            entries
                .first()
                .map(|entry| entry.0.clone())
                .unwrap_or_default()
        } else {
            path
        };
        detail_box(
            Some(detail_head(icon, head_path, review)),
            diff_body(&entries, &output),
        )
    } else if call.title == "shell" && !output.is_empty() {
        shell_detail(&input_str(call, "command"), &output)
    } else if let Some(results) = search_results(call) {
        detail_box(None, search_body(&results))
    } else {
        let head = match call.title.as_str() {
            "read" => Some(detail_head(
                "file",
                path.clone(),
                jumps.map(|jumps| {
                    let jumps = jumps.clone();
                    let path = path.clone();
                    action("Open", move || {
                        jumps.store.borrow_mut().fs_read(&path);
                        jumps.show_tab(1);
                    })
                }),
            )),
            "web_fetch" => Some(detail_head(
                "globe",
                input_str(call, "url"),
                jumps.map(|jumps| {
                    let jumps = jumps.clone();
                    action("Reader", move || jumps.show_tab(4))
                }),
            )),
            _ => None,
        };
        let language = if call.title == "read" {
            super::detail::language_for(&path)
        } else {
            String::new()
        };
        detail_box(head, code_body(&output, &language, call.title != "read"))
    };
    under_head(detail)
}

/// `detail` under its row head, flush with the head's left edge.
pub fn under_head(detail: impl IntoElement) -> AnyElement {
    panel()
        .column()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: 2.0,
            right: 0.0,
            bottom: 4.0,
            left: 0.0,
        })
        .child(detail)
        .into_any()
}

/// The shell detail: the command in the head and the output's tail, with
/// a footer that shows the earlier lines once pressed.
fn shell_detail(command: &str, output: &str) -> Element<Panel> {
    let text = expand_tabs(&strip_ansi(output));
    let total = text.lines().count();
    let full = RwSignal::new(false);
    let shown = full.clone();
    let body = for_each(
        move || vec![shown.get()],
        |all| *all,
        move |all| {
            let lines: Vec<&str> = text.lines().collect();
            let from = if all {
                0
            } else {
                lines.len().saturating_sub(SHELL_TAIL)
            };
            code_body(&lines[from..].join("\n"), "", true)
        },
    )
    .column()
    .width(pct(100.0));
    let mut detail = detail_box(
        Some(detail_head("terminal", format!("$ {command}"), None)),
        body.into_any(),
    );
    let hidden = total.saturating_sub(SHELL_TAIL);
    if hidden > 0 {
        let open = full.clone();
        detail = detail.child(show(
            move || !full.get(),
            move || {
                let open = open.clone();
                footer(format!("{hidden} earlier lines"), move || open.set(true))
            },
        ));
    }
    detail
}

/// The framed well every detail draws in.
pub fn detail_box(head: Option<Element<Panel>>, body: AnyElement) -> Element<Panel> {
    let mut frame = panel()
        .column()
        .width(pct(100.0))
        .background(KAGE_WELL)
        .border(1.0)
        .border_color(KAGE_LINE)
        .corner_radius(12.0)
        .clip(true);
    if let Some(head) = head {
        frame = frame.child(head);
    }
    frame.child(body)
}

/// A detail head: the glyph and mono text over a hairline, and the ghost
/// action at the right.
fn detail_head(icon: &'static str, text: String, action: Option<Element<Panel>>) -> Element<Panel> {
    let mut head = row()
        .width(pct(100.0))
        .height(px(32.0))
        .padding_edges(Edges {
            top: 0.0,
            right: 6.0,
            bottom: 0.0,
            left: DETAIL_PX,
        })
        .gap(Size {
            width: 8.0,
            height: 0.0,
        })
        .align_items(Align::Center)
        .border_edges(Edges {
            top: 0.0,
            right: 0.0,
            bottom: 1.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .child(head_icon(icon))
        .child(
            label(text)
                .text_size(DETAIL_SIZE)
                .family(FontFamily::from(GenericFamily::Monospace))
                .text_color(KAGE_INK)
                .max_lines(Some(1))
                .grow(1.0)
                .min_width(px(0.0)),
        );
    if let Some(action) = action {
        head = head.child(action);
    }
    head
}

/// A 12px Lucide glyph in the muted ink.
fn head_icon(name: &'static str) -> impl IntoElement {
    let source = brand::icon_image(name);
    image(move || source.image())
        .tint(KAGE_MUTED)
        .width(px(12.0))
        .height(px(12.0))
        .shrink(0.0)
}

/// A head's ghost action, filled only on hover.
fn action(text: &'static str, on_press: impl Fn() + 'static) -> Element<Panel> {
    row()
        .height(px(22.0))
        .padding_edges(Edges {
            top: 0.0,
            right: 8.0,
            bottom: 0.0,
            left: 8.0,
        })
        .align_items(Align::Center)
        .corner_radius(8.0)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .focusable()
        .accessible_label(text)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(
            label(text)
                .text_size(DETAIL_SIZE)
                .weight(FontWeight::MEDIUM)
                .text_color(KAGE_INK),
        )
}

/// A pressable line under the body, such as the shell's earlier lines.
fn footer(text: String, on_press: impl Fn() + 'static) -> Element<Panel> {
    row()
        .width(pct(100.0))
        .height(px(30.0))
        .padding_edges(Edges {
            top: 0.0,
            right: DETAIL_PX,
            bottom: 0.0,
            left: DETAIL_PX,
        })
        .align_items(Align::Center)
        .border_edges(Edges {
            top: 1.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .border_color(KAGE_SUBTLE)
        .hover(|patch| patch.background(KAGE_HOVER))
        .role(Role::Button)
        .focusable()
        .accessible_label(text.clone())
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(label(text).text_size(DETAIL_SIZE).text_color(KAGE_FAINT))
}

/// The mono body: `text` highlighted as `language` on the deep fill, as
/// tall as its lines up to [`OUTPUT_MAX_H`], where it starts to scroll.
/// Wrapped bodies fold long lines; others scroll sideways.
fn code_body(text: &str, language: &str, wrap: bool) -> AnyElement {
    let text = expand_tabs(text.strip_suffix('\n').unwrap_or(text));
    let rows = text.split('\n').count();
    let height = body_height(rows);
    let language = language.to_owned();
    panel()
        .column()
        .width(pct(100.0))
        .padding_edges(Edges {
            top: PRE_PY,
            right: 0.0,
            bottom: PRE_PY,
            left: DETAIL_PX,
        })
        .background(KAGE_DEEP)
        .child(show(
            || true,
            move || {
                provide_detail_style();
                code_view(text.clone(), language.clone())
                    .wrap(wrap)
                    .height(px(height))
            },
        ))
        .into_any()
}

/// The diff body: one view per structured change, else the call's patch.
fn diff_body(entries: &[(String, String, String)], patch: &str) -> AnyElement {
    let mut body = column().width(pct(100.0)).background(KAGE_DEEP);
    if entries.is_empty() {
        let patch = expand_tabs(patch);
        let rows = patch.lines().count();
        return body
            .child(show(
                || true,
                move || {
                    provide_detail_style();
                    match diff_view_from_unified(&patch) {
                        Ok(view) => view.wrap(true).height(px(body_height(rows))).into_any(),
                        Err(_) => label(patch.clone()).into_any(),
                    }
                },
            ))
            .into_any();
    }
    for (path, old, new) in entries {
        let old = expand_tabs(&with_final_newline(old));
        let new = expand_tabs(&with_final_newline(new));
        let rows = diff_rows(&old, &new);
        let language = super::detail::language_for(path);
        body = body.child(show(
            || true,
            move || {
                provide_detail_style();
                diff_view(&old, &new)
                    .language(language.clone())
                    .wrap(true)
                    .height(px(body_height(rows)))
            },
        ));
    }
    body.into_any()
}

/// The results of a `web_search` call: title, URL and snippet each.
fn search_body(results: &[SearchResult]) -> AnyElement {
    let mut body = column().width(pct(100.0)).padding_edges(Edges {
        top: 4.0,
        right: 0.0,
        bottom: 4.0,
        left: 0.0,
    });
    for (index, result) in results.iter().enumerate() {
        let mut entry = column()
            .width(pct(100.0))
            .padding_edges(Edges {
                top: 7.0,
                right: DETAIL_PX,
                bottom: 7.0,
                left: DETAIL_PX,
            })
            .gap(Size {
                width: 0.0,
                height: 1.0,
            })
            .child(
                label(result.title.clone())
                    .text_size(13.0)
                    .text_color(KAGE_INK_STRONG),
            )
            .child(
                label(result.url.clone())
                    .text_size(11.0)
                    .family(FontFamily::from(GenericFamily::Monospace))
                    .text_color(KAGE_FAINT)
                    .max_lines(Some(1)),
            );
        if !result.snippet.is_empty() {
            entry = entry.child(
                label(result.snippet.clone())
                    .text_size(DETAIL_SIZE)
                    .text_color(KAGE_MUTED),
            );
        }
        if index > 0 {
            entry = entry
                .border_edges(Edges {
                    top: 1.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                })
                .border_color(KAGE_SUBTLE);
        }
        body = body.child(entry);
    }
    scroll(body).max_height(px(OUTPUT_MAX_H)).into_any()
}

/// Sets the mono face the code and diff views read their row height from.
fn provide_detail_style() {
    provide_text_style(TextStyle {
        size: DETAIL_SIZE,
        line_height: DETAIL_LINE / DETAIL_SIZE,
        family: FontFamily::from(GenericFamily::Monospace),
        ..current_text_style()
    });
}

/// The height of a body showing `rows` mono lines, capped so a long one
/// scrolls inside the box.
fn body_height(rows: usize) -> f32 {
    (rows.max(1) as f32 * DETAIL_LINE).min(OUTPUT_MAX_H)
}

/// The rows a diff of `old` and `new` draws: a header per hunk and its
/// lines with three lines of context, as the diff view groups them.
fn diff_rows(old: &str, new: &str) -> usize {
    let old: Vec<&str> = old.split_inclusive('\n').collect();
    let new: Vec<&str> = new.split_inclusive('\n').collect();
    let diff = similar::TextDiff::configure()
        .algorithm(similar::Algorithm::Patience)
        .diff_slices(&old, &new);
    diff.grouped_ops(3)
        .iter()
        .filter(|hunk| !hunk.is_empty())
        .map(|hunk| {
            1 + hunk
                .iter()
                .map(|op| diff.iter_changes(op).count())
                .sum::<usize>()
        })
        .sum()
}

/// `text` ending in a newline. An edit carries snippets, whose missing
/// final newline is not a change worth marking.
fn with_final_newline(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}\n")
    }
}

/// `text` with each tab expanded to the next [`TAB_STOP`] column.
#[must_use]
pub fn expand_tabs(text: &str) -> String {
    if !text.contains('\t') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut column = 0;
    for c in text.chars() {
        match c {
            '\t' => {
                let pad = TAB_STOP - column % TAB_STOP;
                out.extend(std::iter::repeat_n(' ', pad));
                column += pad;
            }
            '\n' => {
                out.push(c);
                column = 0;
            }
            _ => {
                out.push(c);
                column += 1;
            }
        }
    }
    out
}

/// `text` without ANSI CSI and OSC escape sequences.
#[must_use]
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                let mut escaped = false;
                for c in chars.by_ref() {
                    if c == '\u{7}' || (escaped && c == '\\') {
                        break;
                    }
                    escaped = c == '\u{1b}';
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// The structured changes a call carries: path, old text and new text.
fn diff_entries(call: &ToolCallItem) -> Vec<(String, String, String)> {
    call.content
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::Diff(diff) => Some((
                diff.path.clone(),
                diff.old_text.clone().unwrap_or_default(),
                diff.new_text.clone(),
            )),
            _ => None,
        })
        .collect()
}

/// Whether an edit or write call's text is a unified patch.
fn is_patch(call: &ToolCallItem, output: &str) -> bool {
    matches!(call.title.as_str(), "edit" | "write") && super::detail::is_unified_diff(output)
}

/// A string argument of the call's input, or empty.
fn input_str(call: &ToolCallItem, key: &str) -> String {
    call.input
        .as_ref()
        .and_then(|input| input.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// One result a `web_search` call returned.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

/// The results a finished `web_search` call carried as data, if any.
fn search_results(call: &ToolCallItem) -> Option<Vec<SearchResult>> {
    if call.title != "web_search" {
        return None;
    }
    let results = call.raw_output.as_ref()?.get("results")?.as_array()?;
    let results: Vec<SearchResult> = results
        .iter()
        .map(|result| {
            let text = |key: &str| result[key].as_str().unwrap_or_default().to_owned();
            SearchResult {
                title: text("title"),
                url: text("url"),
                snippet: text("snippet"),
            }
        })
        .collect();
    (!results.is_empty()).then_some(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_expand_to_the_next_stop_so_no_tofu_shows() {
        assert_eq!(expand_tabs("     1\tfn main"), "     1  fn main");
        assert_eq!(expand_tabs("\tx\n\ty"), "    x\n    y");
        assert_eq!(expand_tabs("ab\tc"), "ab  c");
    }

    #[test]
    fn a_snippet_diff_marks_no_missing_newline() {
        assert_eq!(with_final_newline("a"), "a\n");
        assert_eq!(with_final_newline("a\n"), "a\n");
        assert_eq!(with_final_newline(""), "");
    }

    #[test]
    fn a_one_line_change_draws_a_header_and_two_rows() {
        assert_eq!(diff_rows("let n = 1;\n", "let n = 2;\n"), 3);
    }

    #[test]
    fn a_long_body_caps_at_the_scroll_height() {
        assert_eq!(body_height(2), 2.0 * DETAIL_LINE);
        assert_eq!(body_height(1000), OUTPUT_MAX_H);
    }
}
