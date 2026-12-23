//! What a finished tool call has to show, read from the call the host
//! kept and the output the loop already capped.
//!
//! The canonical text is always the text of the output. The details name
//! only what the call, the output or its structured value says. When the
//! text does not have the shape its tool writes, because the call failed,
//! the output was cut or another tool took the name, the text itself is
//! the content.

use std::fmt::Write as _;
use std::sync::LazyLock;

use kage_core::agent_report::{AgentReport, unescape};
use kage_core::display::{
    Body, Details, DiffLine, Display, Exit, Facts, FileDiff, Hunk, KeyValue, LineChange, ListItem,
    Target, Tone, TreeRow,
};
use kage_core::event::TOOL_CANCELLED_TEXT;
use kage_core::{MAX_TOOL_RESULT_BYTES, ToolOutput};
use serde_json::Value;

use crate::engine::component_catalog::{Catalog, ComponentId, ToolId};
use crate::rpc::bridge::tool_title;

/// The most bytes the path a call searched may add to its results. It
/// stands in front of every one, so a long path would grow a listing of
/// many short names far past the output it describes.
const MAX_JOINED_BYTES: usize = 1024 * 1024;

/// The built-in tools, as the component catalog lists them.
pub(super) static TOOLS: LazyLock<Vec<ToolId>> = LazyLock::new(|| {
    let catalog = Catalog::builtin();
    let ids = catalog.components().iter().map(|component| component.id);
    ids.filter_map(|id| match id {
        ComponentId::Tool(tool) => Some(tool),
        _ => None,
    })
    .collect()
});

/// The display of `output`, the result of `call`, which holds the name of
/// the tool and the input and is `None` when nobody saw the call start.
pub(super) fn project(call: Option<(&str, &Value)>, output: &ToolOutput) -> Display {
    let known = call.and_then(|(name, input)| {
        let tool = TOOLS.iter().copied().find(|tool| tool.name() == name)?;
        Some((tool, input))
    });
    let mut details = known
        .and_then(|(tool, input)| details(tool, input, output))
        .unwrap_or_else(|| content(Facts::default()));
    let facts = &mut details.facts;
    facts.title = call.map(|(name, _)| tool_title(name));
    facts.target = known.and_then(|(tool, input)| target(tool, input, output));
    if output.is_error {
        facts.badges.retain(|badge| badge.tone != Tone::Success);
        if output.text == TOOL_CANCELLED_TEXT {
            warn(facts, "cancelled");
        } else if facts.badges.iter().all(|badge| badge.tone != Tone::Error) {
            *facts = std::mem::take(facts).badge("failed", Tone::Error);
        }
    }
    if is_cut(output) {
        warn(facts, "output omitted");
    }
    Display {
        text: output.text.clone(),
        details: Some(details),
    }
}

/// The details of a result of `tool`, or `None` when the text is all
/// there is to say. Only a command and an agent have a result to show
/// when they failed.
fn details(tool: ToolId, input: &Value, output: &ToolOutput) -> Option<Details> {
    let reports_failure = matches!(tool, ToolId::Shell | ToolId::Agent | ToolId::Swarm);
    if output.is_error && !reports_failure {
        return None;
    }
    match tool {
        ToolId::Read => image(output),
        ToolId::Write => write(output),
        ToolId::Edit => edit(output),
        ToolId::Shell => shell(input, output),
        ToolId::Grep => grep(input, output),
        ToolId::Find => find(input, output),
        ToolId::Ls => ls(output),
        ToolId::WebFetch => web_fetch(output),
        ToolId::WebSearch => web_search(output),
        ToolId::TodoList => todo_list(input, output),
        ToolId::Agent => Details::agent_report(&output.text),
        ToolId::Swarm => swarm(output),
        ToolId::AskUserQuestion => answers(input, output),
        ToolId::SendMessage | ToolId::ExitPlan => None,
        ToolId::GenerateImage | ToolId::EditImage => image(output).or_else(|| produced(output)),
        ToolId::GenerateSpeech | ToolId::GenerateMusic => produced(output),
        ToolId::McpResource => resources(output),
    }
}

/// What a call of `tool` is about, whether or not it worked. A read names
/// its first line only when it returned text, because an image has no
/// lines and a failed read may have asked for one that is not there.
fn target(tool: ToolId, input: &Value, output: &ToolOutput) -> Option<Target> {
    let made = output.structured.as_ref();
    match tool {
        ToolId::Read => {
            let line = input["start_line"].as_u64();
            Some(Target::Path {
                path: named_path(input)?.to_owned(),
                line: line
                    .filter(|_| !output.is_error && output.media.is_empty())
                    .and_then(|line| u32::try_from(line).ok()),
            })
        }
        ToolId::Write | ToolId::Edit => Some(file(named_path(input)?)),
        ToolId::Grep | ToolId::Find | ToolId::Ls => Some(file(searched_path(input)?)),
        ToolId::WebFetch => made
            .and_then(|made| made["url"].as_str())
            .or_else(|| input["url"].as_str())
            .and_then(Target::web),
        ToolId::GenerateImage
        | ToolId::EditImage
        | ToolId::GenerateSpeech
        | ToolId::GenerateMusic => Some(file(made?["path"].as_str()?)),
        ToolId::Shell
        | ToolId::WebSearch
        | ToolId::TodoList
        | ToolId::Agent
        | ToolId::Swarm
        | ToolId::SendMessage
        | ToolId::AskUserQuestion
        | ToolId::ExitPlan
        | ToolId::McpResource => None,
    }
}

fn write(output: &ToolOutput) -> Option<Details> {
    let wrote = output.structured.as_ref()?;
    let path = wrote["path"].as_str()?;
    let bytes = wrote["bytes"].as_u64()?;
    Some(Details {
        facts: Facts::default().count("bytes", bytes),
        body: Body::KeyValue {
            entries: vec![
                KeyValue::new("path", path),
                KeyValue::new("bytes", bytes.to_string()),
            ],
        },
    })
}

fn edit(output: &ToolOutput) -> Option<Details> {
    let made = output.structured.as_ref()?;
    let hunks = hunks(made["diff"].as_str()?)?;
    let lines = |change: LineChange| {
        let lines = hunks.iter().flat_map(|hunk| &hunk.lines);
        amount(lines.filter(|line| line.change == change).count())
    };
    let facts = Facts::default()
        .count("changes", made["replacements"].as_u64()?)
        .count("lines added", lines(LineChange::Added))
        .count("lines removed", lines(LineChange::Removed));
    Some(Details {
        facts,
        body: Body::Diff {
            files: vec![FileDiff {
                path: made["path"].as_str()?.to_owned(),
                old_path: None,
                hunks,
            }],
        },
    })
}

/// The hunks of the unified `diff` of one file. `None` when a hunk does
/// not hold the lines its header counts.
fn hunks(diff: &str) -> Option<Vec<Hunk>> {
    let mut lines = diff.lines();
    lines.next()?.strip_prefix("--- ")?;
    lines.next()?.strip_prefix("+++ ")?;
    let mut hunks = Vec::new();
    while let Some(header) = lines.next() {
        if header.starts_with('\\') {
            continue;
        }
        let (ranges, _) = header.strip_prefix("@@ -")?.split_once(" @@")?;
        let (old, new) = ranges.split_once(" +")?;
        let (old_start, mut old_left) = range(old)?;
        let (new_start, mut new_left) = range(new)?;
        let mut held = Vec::new();
        while old_left > 0 || new_left > 0 {
            let line = lines.next()?;
            let change = match line.chars().next()? {
                ' ' => LineChange::Context,
                '+' => LineChange::Added,
                '-' => LineChange::Removed,
                '\\' => continue,
                _ => return None,
            };
            if change != LineChange::Added {
                old_left = old_left.checked_sub(1)?;
            }
            if change != LineChange::Removed {
                new_left = new_left.checked_sub(1)?;
            }
            held.push(DiffLine {
                change,
                text: line[1..].to_owned(),
            });
        }
        hunks.push(Hunk {
            old_start,
            new_start,
            lines: held,
        });
    }
    (!hunks.is_empty()).then_some(hunks)
}

/// The first line and the line count of one side of a hunk header. An
/// empty side names the line before it.
fn range(side: &str) -> Option<(u32, u32)> {
    let (start, count) = match side.split_once(',') {
        Some((start, count)) => (start, count.parse().ok()?),
        None => (side, 1),
    };
    let start: u32 = start.parse().ok()?;
    let start = if count == 0 {
        start.checked_add(1)?
    } else {
        start
    };
    Some((start, count))
}

/// A command that ran. A call that was refused or cancelled says nothing
/// about an ending, so it has no run to show. A result that arrived after
/// a cancel is an error whose command may still have ended with code
/// zero. That code is left out, because it would read as a success.
fn shell(input: &Value, output: &ToolOutput) -> Option<Details> {
    let made = output.structured.as_ref();
    let mut facts = Facts::default();
    let timed_out = output.text.strip_prefix("tool shell timed out after ");
    if output.is_error && timed_out.is_some_and(|rest| rest.ends_with("ms")) {
        facts.exit = Some(Exit::TimedOut);
    } else {
        let code = match made.and_then(|made| made.get("exit_code")) {
            Some(Value::Null) => None,
            Some(code) => Some(i32::try_from(code.as_i64()?).ok()?),
            None => match output.text.rsplit_once("\nexit: ")?.1 {
                "signal" => None,
                code => Some(code.parse().ok()?),
            },
        };
        match code {
            Some(0) if output.is_error => {}
            Some(code) => facts.exit = Some(Exit::Exited { code }),
            None => facts = facts.badge("ended by a signal", Tone::Error),
        }
    }
    let cut = |stream: &str| made.is_some_and(|made| made[stream] == true);
    if cut("stdout_truncated") || cut("stderr_truncated") {
        warn(&mut facts, "truncated");
    }
    Some(Details {
        facts,
        body: Body::Run {
            command: input["command"].as_str()?.to_owned(),
            cwd: made
                .and_then(|made| made["cwd"].as_str())
                .map(str::to_owned),
        },
    })
}

/// The matches of a search. A search that found any ends in a line that
/// counts them, so the marker for none cannot be a match.
fn grep(input: &Value, output: &ToolOutput) -> Option<Details> {
    let text = whole(output)?;
    if text == "(no matches)" {
        let facts = tally("matches", 0, false);
        return counts(output, "matches", 0).then(|| listed(facts, Vec::new()));
    }
    let (hits, footer) = text.strip_suffix('\n')?.rsplit_once('\n')?;
    let capped = footer
        .strip_prefix("[... truncated at ")
        .and_then(|rest| rest.split_once(" matches; total "))
        .and_then(|(_, total)| total.strip_suffix("+ ...]"));
    let total = match capped {
        Some(total) => total,
        None => footer.strip_prefix('(')?.strip_suffix(" matches)")?,
    };
    let hits: Vec<&str> = hits.split('\n').collect();
    if total.parse::<usize>() != Ok(hits.len()) || !counts(output, "matches", hits.len()) {
        return None;
    }
    let facts = tally("matches", hits.len(), capped.is_some());
    if !joins(input, hits.len()) {
        return Some(content(facts));
    }
    let items = hits.into_iter().map(|line| hit(input, line));
    Some(listed(facts, items.collect::<Option<_>>()?))
}

/// One `path:line:text` match. The path and the text can hold a number
/// between colons too, so a match that reads in more than one way stays
/// whole and names no place.
fn hit(input: &Value, found: &str) -> Option<ListItem> {
    let mut readings = found.match_indices(':').filter_map(|(at, _)| {
        let (line, text) = found[at + 1..].split_once(':')?;
        let numbered = !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_digit());
        numbered.then_some((&found[..at], line, text))
    });
    let (path, line, text) = readings.next()?;
    Some(match line.parse::<u32>() {
        Ok(line) if readings.next().is_none() => ListItem {
            text: text.to_owned(),
            target: Some(Target::Path {
                path: under(input, path),
                line: Some(line),
            }),
        },
        _ => ListItem {
            text: found.to_owned(),
            target: None,
        },
    })
}

fn find(input: &Value, output: &ToolOutput) -> Option<Details> {
    let (paths, truncated) = entries(output, "matches", "(no matches)", false)?;
    let facts = tally("matches", paths.len(), truncated);
    if !joins(input, paths.len()) {
        return Some(content(facts));
    }
    let items = paths.into_iter().map(|path| ListItem {
        text: path.to_owned(),
        target: Some(file(&under(input, path))),
    });
    Some(listed(facts, items.collect()))
}

fn ls(output: &ToolOutput) -> Option<Details> {
    let (lines, truncated) = entries(output, "count", "(empty)", true)?;
    let rows = lines
        .into_iter()
        .map(|line| {
            let (kind, name) = line.split_once(' ')?;
            let kind = match kind {
                "f" => "file",
                "d" => "directory",
                "l" => "symlink",
                "?" => "other",
                _ => return None,
            };
            Some(vec![kind.to_owned(), name.to_owned()])
        })
        .collect::<Option<Vec<_>>>()?;
    let facts = tally("entries", rows.len(), truncated);
    Some(table(facts, &["kind", "name"], rows))
}

fn web_fetch(output: &ToolOutput) -> Option<Details> {
    let made = output.structured.as_ref()?;
    let status = made["status"].as_u64()?;
    let tone = if status < 400 {
        Tone::Neutral
    } else {
        Tone::Warning
    };
    let mut facts = Facts::default().badge(format!("HTTP {status}"), tone);
    if made["truncated"] == true {
        warn(&mut facts, "truncated");
    }
    Some(content(facts))
}

fn web_search(output: &ToolOutput) -> Option<Details> {
    let found = output.structured.as_ref()?["results"].as_array()?;
    let items = found
        .iter()
        .map(|result| {
            let mut text = result["title"].as_str()?.to_owned();
            if let Some(snippet) = result["snippet"].as_str().filter(|text| !text.is_empty()) {
                text.push('\n');
                text.push_str(snippet);
            }
            Some(ListItem {
                text,
                target: Target::web(result["url"].as_str()?),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(listed(tally("results", items.len(), false), items))
}

/// The tasks a write stored. A recorded result keeps only its text, whose
/// lines can belong to one title, so the tasks then come from the call and
/// only when the text is exactly what the tool writes for them. A result
/// that only reads the list has no other source and is its text.
fn todo_list(input: &Value, output: &ToolOutput) -> Option<Details> {
    let text = whole(output)?;
    let stored = output.structured.as_ref();
    let mut rows = Vec::new();
    let mut written = String::from("Todo list updated.\nCurrent todo list:");
    for task in stored.unwrap_or(&input["todos"]).as_array()? {
        let title = task["title"].as_str()?.trim();
        let (mark, status) = match task["status"].as_str()? {
            "pending" => (' ', "pending"),
            "in_progress" => ('~', "in progress"),
            "done" => ('x', "done"),
            _ => return None,
        };
        let _ = write!(written, "\n  [{mark}] {title}");
        rows.push(vec![status.to_owned(), title.to_owned()]);
    }
    if rows.is_empty() {
        "Todo list cleared.".clone_into(&mut written);
    }
    if stored.is_none() && text != written {
        return None;
    }
    let done = rows.iter().filter(|row| row[0] == "done").count();
    let facts = Facts::default()
        .count("tasks", amount(rows.len()))
        .count("done", amount(done));
    Some(table(facts, &["status", "task"], rows))
}

/// The agents of a swarm with the item each one worked on. `None` when
/// they are not the ones the summary line counts.
fn swarm(output: &ToolOutput) -> Option<Details> {
    let (summary, mut rest) = whole(output)?.split_once('\n')?;
    let mut rows = Vec::new();
    while let Some(element) = rest.strip_prefix("<swarm description=\"") {
        let (attributes, element) = element.split_once("\">\n")?;
        let (_, item) = attributes.split_once("\" item=\"")?;
        let (agent, after) = element.split_once("\n</agent>")?;
        let after = after.strip_prefix("\n</swarm>")?;
        let report = AgentReport::parse(&format!("{agent}\n</agent>"))?;
        rows.push(vec![
            unescape(&item.replace("&#10;", "\n")),
            report.name,
            report.state.as_str().to_owned(),
            report.body,
        ]);
        rest = after.strip_prefix('\n').unwrap_or(after);
    }
    let mut facts = Facts::default();
    for part in summary.split(", ") {
        let (state, count) = part.split_once(": ")?;
        let agents = rows.iter().filter(|row| row[2] == state).count();
        if count.parse::<usize>() != Ok(agents) {
            return None;
        }
        facts = facts.count(state, amount(agents));
    }
    (!rows.is_empty()).then(|| table(facts, &["item", "agent", "state", "report"], rows))
}

/// The questions of the call, each with the answer the text gives it.
/// `None` when an answer holds the start of the next one, because then
/// nothing says where it ends.
fn answers(input: &Value, output: &ToolOutput) -> Option<Details> {
    let mut rest = whole(output)?.strip_prefix("The user answered:")?;
    let questions = input["questions"]
        .as_array()?
        .iter()
        .map(|asked| asked["question"].as_str())
        .collect::<Option<Vec<_>>>()?;
    let mut entries = Vec::new();
    for (index, question) in questions.iter().enumerate() {
        rest = rest.strip_prefix(&format!("\n- {question}: "))?;
        let end = match questions.get(index + 1) {
            Some(next) => {
                let next = format!("\n- {next}: ");
                let at = rest.find(&next)?;
                if rest[at + 1..].contains(&next) {
                    return None;
                }
                at
            }
            None => rest.len(),
        };
        entries.push(KeyValue::new(*question, &rest[..end]));
        rest = &rest[end..];
    }
    (!entries.is_empty()).then(|| Details {
        facts: Facts::default(),
        body: Body::KeyValue { entries },
    })
}

/// The one image a result came with. Several have no single body, and
/// all of them stay in the content beside the text.
fn image(output: &ToolOutput) -> Option<Details> {
    let [only] = output.media.as_slice() else {
        return None;
    };
    Some(Details {
        facts: Facts::default(),
        body: Body::image(&only.mime, &only.data)?,
    })
}

/// What a media tool recorded about the media it made.
fn produced(output: &ToolOutput) -> Option<Details> {
    let made = output.structured.as_ref()?;
    let entries: Vec<KeyValue> = ["model", "voice", "source", "seed", "note", "link", "path"]
        .into_iter()
        .filter_map(|key| {
            let value = match made.get(key)? {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                _ => return None,
            };
            Some(KeyValue::new(key, value))
        })
        .collect();
    (!entries.is_empty()).then(|| Details {
        facts: Facts::default(),
        body: Body::KeyValue { entries },
    })
}

/// The listing of an MCP server, with its resources and templates under
/// their headings. The contents of a resource are plain text.
fn resources(output: &ToolOutput) -> Option<Details> {
    let mut rows = Vec::new();
    for section in whole(output)?.split("\n\n") {
        let mut lines = section.split('\n');
        let heading = lines.next()?.strip_suffix(':')?;
        let fetchable = heading.starts_with("Resources of `");
        if !fetchable && !heading.starts_with("Resource templates of `") {
            return None;
        }
        rows.push(TreeRow {
            depth: 0,
            text: heading.to_owned(),
            target: None,
        });
        for line in lines {
            let text = line.strip_prefix("- ")?;
            let (uri, _) = text.split_once(" (")?;
            rows.push(TreeRow {
                depth: 1,
                text: text.to_owned(),
                target: Target::web(uri).filter(|_| fetchable),
            });
        }
    }
    let listed = rows.iter().filter(|row| row.depth == 1).count();
    Some(Details {
        facts: Facts::default().count("entries", amount(listed)),
        body: Body::Tree { rows },
    })
}

fn content(facts: Facts) -> Details {
    Details {
        facts,
        body: Body::Text { language: None },
    }
}

fn listed(facts: Facts, items: Vec<ListItem>) -> Details {
    Details {
        facts,
        body: Body::List { items },
    }
}

/// The facts of a listing that holds `count` things and may lack more.
fn tally(label: &str, count: usize, truncated: bool) -> Facts {
    let mut facts = Facts::default().count(label, amount(count));
    if truncated {
        warn(&mut facts, "truncated");
    }
    facts
}

fn table(facts: Facts, columns: &[&str], rows: Vec<Vec<String>>) -> Details {
    Details {
        facts,
        body: Body::Table {
            columns: columns.iter().map(|&column| column.to_owned()).collect(),
            rows,
        },
    }
}

fn warn(facts: &mut Facts, label: &str) {
    *facts = std::mem::take(facts).badge(label, Tone::Warning);
}

fn file(path: &str) -> Target {
    Target::Path {
        path: path.to_owned(),
        line: None,
    }
}

/// The entries of a listing, and whether more were left out. A file can
/// have the name of the marker for `none` or of the note about the rest,
/// so the structured value says which of them the text holds. Without one
/// they are only read when every entry is `marked` with its kind, which
/// they are not. `None` when the text does not fit the structured value.
fn entries<'a>(
    output: &'a ToolOutput,
    key: &str,
    none: &str,
    marked: bool,
) -> Option<(Vec<&'a str>, bool)> {
    let text = whole(output)?;
    let made = output.structured.as_ref();
    let mut lines: Vec<&str> = text.split('\n').collect();
    let noted = lines.last().is_some_and(|last| {
        last.starts_with("[... truncated at ") && last.ends_with(" entries ...]")
    });
    if made.is_none() && !marked && (noted || text == none) {
        return None;
    }
    let truncated = made.map_or(noted, |made| made["truncated"] == true);
    if truncated {
        lines.pop().filter(|_| noted)?;
    }
    if text == none && made.is_none_or(|made| made[key] == 0) {
        lines.clear();
    }
    counts(output, key, lines.len()).then_some((lines, truncated))
}

/// Whether the structured value agrees that there are `shown` entries. A
/// replayed result has no structured value to disagree.
fn counts(output: &ToolOutput, key: &str, shown: usize) -> bool {
    output
        .structured
        .as_ref()
        .is_none_or(|made| made[key].as_u64() == Some(amount(shown)))
}

/// The path a call names, exactly as it names it.
fn named_path(input: &Value) -> Option<&str> {
    ["path", "filePath"]
        .into_iter()
        .find_map(|key| input[key].as_str())
}

/// The path a call searches, which it can leave out. The tools read an
/// empty one and the word `null` as left out.
fn searched_path(input: &Value) -> Option<&str> {
    named_path(input).filter(|path| !matches!(*path, "" | "null"))
}

/// Whether the path the call searched can stand in front of each of
/// `found` results.
fn joins(input: &Value, found: usize) -> bool {
    let root = searched_path(input).map_or(0, str::len);
    root.saturating_mul(found) <= MAX_JOINED_BYTES
}

/// `found`, which is relative to the path the call searched, as a path
/// from where that one starts. It is empty when the call searched one
/// file.
fn under(input: &Value, found: &str) -> String {
    match searched_path(input) {
        Some(root) if found.is_empty() => root.to_owned(),
        Some(root) if root != "." => format!("{}/{found}", root.trim_end_matches('/')),
        _ => found.to_owned(),
    }
}

/// The text of `output`, unless the loop cut it, which leaves lines that
/// are not the tool's.
fn whole(output: &ToolOutput) -> Option<&str> {
    (!is_cut(output)).then_some(output.text.as_str())
}

/// Whether the loop cut the text or dropped the structured value.
fn is_cut(output: &ToolOutput) -> bool {
    let dropped = output
        .structured
        .as_ref()
        .is_some_and(|made| made.get("bytes_omitted").is_some());
    let marker = " bytes of output omitted; narrow the request to see them ...]";
    dropped || (output.text.len() > MAX_TOOL_RESULT_BYTES - 256 && output.text.contains(marker))
}

fn amount(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}
