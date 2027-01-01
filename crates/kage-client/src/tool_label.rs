//! One describer for tool calls.
//!
//! [`describe`] turns a tool name and its JSON input into a verb-first
//! [`ToolLabel`] (`Read README.md`, `Ran cargo test`,
//! `Edited src/lib.rs (+1 -1)`), and [`question`] into the title of an
//! approval. Every client reads tool calls through this module, so a tool
//! reads the same everywhere.

use kage_core::diff::EditDiff;
use kage_core::protocol::{ASK_USER_QUESTION_TOOL, EXIT_PLAN_TOOL};
use serde_json::Value;

/// Lifecycle of one tool call as the conversation shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolPhase {
    /// The model is still streaming the call's arguments.
    Streaming,
    /// The arguments are complete and the call waits its turn to run.
    Queued,
    /// The call waits for the user's approval.
    Waiting,
    /// The user approved the call, which waits for the other calls of
    /// its batch to be answered or to run.
    Approved,
    /// The tool is executing.
    Running,
    /// The tool finished successfully.
    Done,
    /// The tool finished with an error.
    Failed,
    /// The user denied the call.
    Denied,
    /// The run ended before the tool finished.
    Interrupted,
}

/// What a folded tool row shows below its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolBody {
    /// Nothing: read-only tools only show their header.
    Hidden,
    /// The last lines of the output (`shell`).
    Tail,
    /// The change as `-` and `+` lines (`edit`).
    Diff,
    /// The first lines of the output.
    Head,
    /// The plan document of an `exit_plan` call as Markdown.
    Plan,
}

/// Verb-first description of one tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolLabel {
    /// Plain verb for a call that has not run or did not do its work,
    /// such as `Read` or `Edit`.
    pub verb: &'static str,
    /// Verb while the call runs, such as `Reading`.
    pub verb_live: &'static str,
    /// Verb once the call finished, such as `Read`.
    pub verb_done: &'static str,
    /// What the call acts on: a path, a command, a pattern, or the
    /// tool name for tools without a tailored summary. Always one line.
    pub target: String,
    /// The whole target an unfolded row wraps instead of cutting. It
    /// differs from [`Self::target`] only where that keeps the first
    /// line: a `shell` command and an agent's description.
    pub full_target: String,
    /// Extra facts painted after the target, such as `(+1 -1)`. Empty
    /// when there are none.
    pub stats: String,
    /// Whether the tool only reads local state. Only read-only calls
    /// are grouped into an `Explored` row.
    pub read_only: bool,
    /// What the folded row shows below the header.
    pub body: ToolBody,
}

impl ToolLabel {
    fn body(mut self, body: ToolBody) -> Self {
        self.body = body;
        self
    }

    fn full(mut self, full_target: String) -> Self {
        self.full_target = full_target;
        self
    }

    /// The verb for a call in `phase`: live while it runs, past once it
    /// did its work, plain otherwise. `ran` says a failed call still did
    /// its work, like a command that exited non-zero.
    #[must_use]
    pub fn verb_for(&self, phase: ToolPhase, ran: bool) -> &'static str {
        match phase {
            ToolPhase::Running => self.verb_live,
            ToolPhase::Done => self.verb_done,
            ToolPhase::Failed if ran => self.verb_done,
            _ => self.verb,
        }
    }

    /// The stats for a call in `phase`. A write or edit that failed,
    /// was denied or was interrupted shows none, since it made no such
    /// change. Other stats describe the arguments and always show.
    #[must_use]
    pub fn stats_for(&self, phase: ToolPhase) -> &str {
        match phase {
            ToolPhase::Failed | ToolPhase::Denied | ToolPhase::Interrupted
                if matches!(self.verb, "Write" | "Edit") =>
            {
                ""
            }
            _ => &self.stats,
        }
    }
}

/// Describe a tool call from its name and (possibly partial) input.
///
/// Built-in tools get a tailored verb and target. MCP tools
/// (`server__tool`) read as `Called server.tool`, and any other tool
/// as `Called <tool>` with its arguments summarized on one line in
/// [`ToolLabel::stats`].
#[must_use]
pub fn describe(name: &str, input: &Value) -> ToolLabel {
    let path = || field(input, "path").to_owned();
    let mut described = match name {
        "read" => {
            label(["Read", "Reading", "Read"], path(), read_range(input)).body(ToolBody::Hidden)
        }
        "write" => {
            let lines = field(input, "content").lines().count();
            let stats = if lines == 0 {
                String::new()
            } else {
                format!("({lines} {})", plural(lines, "line", "lines"))
            };
            label(["Write", "Writing", "Wrote"], path(), stats)
        }
        "edit" => edit_label(input, &EditDiff::from_input(input)),
        "shell" => {
            let command = field(input, "command");
            let shown = match one_line(command) {
                line if line.is_empty() => "a command".to_owned(),
                line => line,
            };
            label(["Run", "Running", "Ran"], shown, String::new())
                .full(command.trim().to_owned())
                .body(ToolBody::Tail)
        }
        "ls" => {
            let dir = match field(input, "path") {
                "" | "null" => ".",
                path => path,
            };
            label(["List", "Listing", "Listed"], dir.to_owned(), String::new())
                .body(ToolBody::Hidden)
        }
        "find" | "grep" => label(
            ["Search", "Searching", "Searched"],
            search_target(input),
            String::new(),
        )
        .body(ToolBody::Hidden),
        "web_fetch" => label(
            ["Fetch", "Fetching", "Fetched"],
            field(input, "url").to_owned(),
            String::new(),
        ),
        "todo_list" => label(["Todo", "Todo", "Todo"], todo_summary(input), String::new())
            .body(ToolBody::Hidden),
        "agent" => {
            let description = field(input, "description").trim();
            let with_agent = |description: String| {
                if description.is_empty() {
                    agent_name(input).to_owned()
                } else {
                    format!("{}: {description}", agent_name(input))
                }
            };
            label(
                ["Agent", "Agent", "Agent"],
                with_agent(one_line(description)),
                String::new(),
            )
            .full(with_agent(description.to_owned()))
        }
        "swarm" => {
            let description = field(input, "description").trim();
            label(
                ["Swarm", "Swarm", "Swarmed"],
                one_line(description),
                String::new(),
            )
            .full(description.to_owned())
        }
        EXIT_PLAN_TOOL => label(
            ["Plan", "Planning", "Plan"],
            plan_title(input),
            String::new(),
        )
        .body(ToolBody::Plan),
        ASK_USER_QUESTION_TOOL => label(
            ["Ask", "Asking", "Asked"],
            question_headers(input),
            String::new(),
        ),
        _ => label(
            ["Call", "Calling", "Called"],
            display_name(name),
            arg_summary(input),
        ),
    };
    described.read_only = crate::explore::is_exploring(name);
    described
}

/// Describe an `edit` call from its input and the change it makes, which
/// spares reading a large change out of the input again.
#[must_use]
pub fn edit_label(input: &Value, diff: &EditDiff) -> ToolLabel {
    let path = field(input, "path").to_owned();
    let stats = if diff.added + diff.removed == 0 {
        String::new()
    } else {
        format!("(+{} -{})", diff.added, diff.removed)
    };
    ToolLabel {
        verb: "Edit",
        verb_live: "Editing",
        verb_done: "Edited",
        full_target: path.clone(),
        target: path,
        stats,
        read_only: false,
        body: ToolBody::Diff,
    }
}

/// The approval title for a call, such as `Run this command?` or
/// `Edit src/lib.rs?`. A `write` that `replaces` a file says so.
#[must_use]
pub fn question(name: &str, input: &Value, replaces: bool) -> String {
    if name == "shell" {
        return "Run this command?".to_owned();
    }
    if name == EXIT_PLAN_TOOL {
        return "Ready to build with this plan?".to_owned();
    }
    if name == "agent" {
        return format!("Start agent {}?", agent_name(input));
    }
    let label = describe(name, input);
    if label.target.is_empty() {
        return format!("Allow {}?", display_name(name));
    }
    let verb = match label.verb {
        "Call" => "Allow",
        "Write" if replaces => "Replace",
        verb => verb,
    };
    format!("{verb} {}?", label.target)
}

/// The title of an `exit_plan` call: its plan's first `#` heading.
#[must_use]
pub fn plan_title(input: &Value) -> String {
    field(input, "plan")
        .lines()
        .find_map(|line| line.strip_prefix("# "))
        .map_or_else(|| "for review".to_owned(), |title| title.trim().to_owned())
}

/// A label from its `[plain, live, done]` verbs.
fn label(
    [verb, verb_live, verb_done]: [&'static str; 3],
    target: String,
    stats: String,
) -> ToolLabel {
    ToolLabel {
        verb,
        verb_live,
        verb_done,
        full_target: target.clone(),
        target,
        stats,
        read_only: false,
        body: ToolBody::Head,
    }
}

/// The headers of the questions an `ask_user_question` input asks,
/// joined, such as `Auth method, Storage`.
fn question_headers(input: &Value) -> String {
    input["questions"]
        .as_array()
        .map(|questions| {
            questions
                .iter()
                .filter_map(|q| q["header"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// The definition an `agent` call starts. The tool defaults to
/// `general`.
fn agent_name(input: &Value) -> &str {
    match field(input, "agent") {
        "" => "general",
        name => name,
    }
}

fn read_range(input: &Value) -> String {
    let line = |key| input.get(key).and_then(Value::as_u64);
    match (line("start_line"), line("end_line")) {
        (Some(start), Some(end)) => format!("lines {start}-{end}"),
        (Some(start), None) => format!("from line {start}"),
        (None, Some(end)) => format!("lines 1-{end}"),
        (None, None) => String::new(),
    }
}

fn search_target(input: &Value) -> String {
    let pattern = format!("\"{}\"", field(input, "pattern"));
    match field(input, "path") {
        "" | "." => pattern,
        path => format!("{pattern} in {path}"),
    }
}

/// What a `todo_list` call shows in the transcript: how many tasks and
/// how many are done, the same shape the pinned strip heads with. A
/// call with no `todos` is a read, which has nothing to summarize.
fn todo_summary(input: &Value) -> String {
    let Some(items) = input.get("todos").and_then(Value::as_array) else {
        return String::new();
    };
    if items.is_empty() {
        return "empty".to_owned();
    }
    let done = items
        .iter()
        .filter(|t| field(t, "status") == "done")
        .count();
    format!("{done}/{}", items.len())
}

fn display_name(name: &str) -> String {
    match name.split_once("__") {
        Some((server, tool)) if !server.is_empty() && !tool.is_empty() => {
            format!("{server}.{tool}")
        }
        _ => name.to_owned(),
    }
}

fn arg_summary(input: &Value) -> String {
    if input.is_object() || input.is_null() {
        let args = args(input).into_iter();
        let args: Vec<_> = args.map(|(key, value)| format!("{key}: {value}")).collect();
        return args.join(", ");
    }
    one_line(&value_text(input))
}

/// The arguments of a call as keys and one-line values. A value is cut to
/// its first line with a `(+N lines)` note, one that is no string is
/// compact JSON, and a null one counts as absent.
#[must_use]
pub fn args(input: &Value) -> Vec<(&str, String)> {
    let args = input.as_object().into_iter().flatten();
    args.filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.as_str(), one_line(&value_text(value))))
        .collect()
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn one_line(s: &str) -> String {
    let mut lines = s.trim().lines();
    let first = lines.next().unwrap_or_default();
    match lines.count() {
        0 => first.to_owned(),
        more => format!("{first} (+{more} {})", plural(more, "line", "lines")),
    }
}

/// `one` when `n` is 1, else `many`.
#[must_use]
pub fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

/// The text argument `key` of a call, empty when it has none. The path of
/// a file is found under either name the tools take it by.
#[must_use]
pub fn field<'a>(input: &'a Value, key: &str) -> &'a str {
    let value = match key {
        "path" => kage_core::permissions::named_path(input),
        _ => input.get(key).and_then(Value::as_str),
    };
    value.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn verbs_and_target(name: &str, input: &Value) -> (&'static str, &'static str, String) {
        let l = describe(name, input);
        (l.verb_live, l.verb_done, l.target)
    }

    #[test]
    fn builtin_tools_get_verbs_and_targets() {
        let cases = [
            (
                "read",
                json!({"path": "README.md"}),
                "Reading",
                "Read",
                "README.md",
            ),
            (
                "write",
                json!({"path": "a.rs", "content": "x"}),
                "Writing",
                "Wrote",
                "a.rs",
            ),
            (
                "edit",
                json!({"path": "a.rs", "old_str": "x", "new_str": "y"}),
                "Editing",
                "Edited",
                "a.rs",
            ),
            (
                "shell",
                json!({"command": "cargo test"}),
                "Running",
                "Ran",
                "cargo test",
            ),
            ("ls", json!({"path": "src"}), "Listing", "Listed", "src"),
            ("ls", json!({}), "Listing", "Listed", "."),
            (
                "find",
                json!({"pattern": "**/*.rs"}),
                "Searching",
                "Searched",
                "\"**/*.rs\"",
            ),
            (
                "grep",
                json!({"pattern": "fn main", "path": "crates/"}),
                "Searching",
                "Searched",
                "\"fn main\" in crates/",
            ),
            (
                "grep",
                json!({"pattern": "foo", "path": "."}),
                "Searching",
                "Searched",
                "\"foo\"",
            ),
            (
                "web_fetch",
                json!({"url": "https://x.dev"}),
                "Fetching",
                "Fetched",
                "https://x.dev",
            ),
        ];
        for (name, input, live, done, target) in cases {
            assert_eq!(
                verbs_and_target(name, &input),
                (live, done, target.to_owned()),
                "{name}"
            );
        }
    }

    #[test]
    fn builtin_stats_bodies_and_read_only() {
        let read = describe(
            "read",
            &json!({"path": "a", "start_line": 2, "end_line": 4}),
        );
        assert_eq!(read.stats, "lines 2-4");
        assert!(read.read_only);
        assert_eq!(read.body, ToolBody::Hidden);

        let edit = describe(
            "edit",
            &json!({"path": "a", "old_str": "x", "new_str": "y\nz"}),
        );
        assert_eq!(edit.stats, "(+2 -1)");
        assert_eq!(edit.body, ToolBody::Diff);
        assert!(!edit.read_only);

        let write = describe("write", &json!({"path": "a", "content": "one\ntwo\n"}));
        assert_eq!(write.stats, "(2 lines)");

        assert_eq!(
            describe("shell", &json!({"command": "ls"})).body,
            ToolBody::Tail
        );
        assert!(describe("grep", &json!({"pattern": "x"})).read_only);
        assert!(describe("ls", &json!({})).read_only);
        assert!(!describe("web_fetch", &json!({"url": "u"})).read_only);
    }

    #[test]
    fn multiline_shell_command_reads_as_one_line() {
        let l = describe(
            "shell",
            &json!({"command": "cd x\ncargo build\ncargo test"}),
        );
        assert_eq!(l.target, "cd x (+2 lines)");
    }

    #[test]
    fn null_arguments_count_as_absent() {
        assert_eq!(describe("ls", &json!({"path": null})).target, ".");
        assert_eq!(describe("ls", &json!({"path": "null"})).target, ".");
        assert_eq!(
            describe("grep", &json!({"pattern": "x", "path": null})).target,
            "\"x\""
        );
        let l = describe("custom_tool", &json!({"a": null, "b": 1}));
        assert_eq!(l.stats, "b: 1");
        assert_eq!(
            args(&json!({"path": null, "recursive": false})),
            [("recursive", "false".to_owned())]
        );
    }

    #[test]
    fn full_target_keeps_every_line() {
        let l = describe("shell", &json!({"command": "  cd x\ncargo test\n"}));
        assert_eq!(l.target, "cd x (+1 line)");
        assert_eq!(l.full_target, "cd x\ncargo test");
        let read = describe("read", &json!({"path": "a.rs"}));
        assert_eq!(read.full_target, read.target);
        let agent = describe("agent", &json!({"agent": "explore", "description": "a\nb"}));
        assert_eq!(agent.target, "explore: a (+1 line)");
        assert_eq!(agent.full_target, "explore: a\nb");
    }

    #[test]
    fn partial_input_describes_without_panicking() {
        assert_eq!(describe("edit", &Value::Null).target, "");
        assert_eq!(describe("edit", &json!({"path": "a"})).stats, "");
        assert_eq!(describe("shell", &json!({})).target, "a command");
    }

    #[test]
    fn mcp_tools_read_as_server_dot_tool() {
        let l = describe("github__create_issue", &json!({"repo": "qaidvoid/kage"}));
        assert_eq!((l.verb_live, l.verb_done), ("Calling", "Called"));
        assert_eq!(l.target, "github.create_issue");
        assert_eq!(l.stats, "repo: qaidvoid/kage");
        assert!(!l.read_only);
        assert_eq!(l.body, ToolBody::Head);
        assert_eq!(describe("__odd", &json!({})).target, "__odd");
    }

    #[test]
    fn unknown_tool_falls_back_to_called_with_a_summary() {
        let l = describe(
            "custom_tool",
            &json!({"count": 3, "note": "first\nsecond", "tags": ["a"]}),
        );
        assert_eq!((l.verb_done, l.target.as_str()), ("Called", "custom_tool"));
        assert_eq!(l.stats, "count: 3, note: first (+1 line), tags: [\"a\"]");
        assert_eq!(describe("custom_tool", &Value::Null).stats, "");
    }

    #[test]
    fn questions_name_the_action() {
        assert_eq!(
            question("shell", &json!({"command": "ls"}), false),
            "Run this command?"
        );
        assert_eq!(
            question("edit", &json!({"path": "src/a.rs"}), false),
            "Edit src/a.rs?"
        );
        assert_eq!(question("write", &json!({"path": "b"}), false), "Write b?");
        assert_eq!(question("write", &json!({"path": "b"}), true), "Replace b?");
        assert_eq!(
            question("github__create_issue", &json!({}), false),
            "Allow github.create_issue?"
        );
        assert_eq!(question("edit", &json!({}), false), "Allow edit?");
    }

    #[test]
    fn agent_calls_read_as_the_agent_and_its_task() {
        let input = json!({"agent": "explore", "description": "map exports", "prompt": "p"});
        let l = describe("agent", &input);
        assert_eq!((l.verb_live, l.verb_done), ("Agent", "Agent"));
        assert_eq!(l.target, "explore: map exports");
        assert_eq!(l.body, ToolBody::Head);
        assert!(!l.read_only);
        assert_eq!(describe("agent", &json!({})).target, "general");
        assert_eq!(question("agent", &input, false), "Start agent explore?");
        assert_eq!(question("agent", &json!({}), false), "Start agent general?");
    }

    #[test]
    fn todo_calls_show_progress() {
        let read = describe("todo_list", &json!({}));
        assert_eq!((read.verb_live, read.verb_done), ("Todo", "Todo"));
        // A read carries no list, so there is nothing to summarize.
        assert_eq!(read.target, "");

        let one = describe(
            "todo_list",
            &json!({"todos": [{"title": "a", "status": "pending"}]}),
        );
        assert_eq!(one.target, "0/1");

        let three = describe(
            "todo_list",
            &json!({"todos": [
                {"title": "a", "status": "done"},
                {"title": "b", "status": "in_progress"},
                {"title": "c", "status": "pending"},
            ]}),
        );
        assert_eq!(three.target, "1/3");
        assert_eq!(describe("todo_list", &json!({"todos": []})).target, "empty");
        // A partial stream can carry the array before the first item's
        // fields land, so an item with no status counts as not done.
        let partial = describe("todo_list", &json!({"todos": [{"title": "reading"}]}));
        assert_eq!(partial.target, "0/1");
    }

    #[test]
    fn verbs_follow_the_phase() {
        let edit = describe(
            "edit",
            &json!({"path": "a.rs", "old_str": "x", "new_str": "y"}),
        );
        let shell = describe("shell", &json!({"command": "make"}));
        for phase in [ToolPhase::Streaming, ToolPhase::Queued, ToolPhase::Waiting] {
            assert_eq!(shell.verb_for(phase, false), "Run");
        }
        assert_eq!(shell.verb_for(ToolPhase::Running, false), "Running");
        assert_eq!(shell.verb_for(ToolPhase::Done, false), "Ran");
        assert_eq!(shell.verb_for(ToolPhase::Failed, true), "Ran");
        assert_eq!(edit.verb_for(ToolPhase::Failed, false), "Edit");
        assert_eq!(edit.verb_for(ToolPhase::Denied, false), "Edit");
        assert_eq!(edit.verb_for(ToolPhase::Interrupted, false), "Edit");
        assert_eq!(edit.stats_for(ToolPhase::Done), "(+1 -1)");
        assert_eq!(edit.stats_for(ToolPhase::Failed), "");
        assert_eq!(edit.stats_for(ToolPhase::Denied), "");
    }

    #[test]
    fn failed_calls_keep_their_argument_summary() {
        let call = describe(
            "mcp_resource",
            &json!({"server": "fix", "uri": "test://nope"}),
        );
        let done = call.stats_for(ToolPhase::Done).to_owned();
        assert!(done.contains("test://nope"), "{done:?}");
        for phase in [ToolPhase::Failed, ToolPhase::Denied, ToolPhase::Interrupted] {
            assert_eq!(call.stats_for(phase), done);
        }
        let read = describe("read", &json!({"path": "a.rs", "start_line": 3}));
        assert_eq!(read.stats_for(ToolPhase::Failed), "from line 3");
    }
}
