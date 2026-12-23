//! The semantic display contract for tool results.
//!
//! A [`Display`] is canonical plain text with optional typed [`Details`]
//! that say what the text means. The text is complete on its own and is
//! the only copy, so a client that cannot read the details shows it and
//! loses no output. Details carry facts and data. They never carry
//! markup, colors, terminal sequences or instructions to fetch anything.
//!
//! No type here contains itself. A tree is a flat list of rows with a
//! depth, so untrusted details cannot nest without limit.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ToolMedia;

/// Version of the encoded [`Details`]. A change that an existing reader
/// would misread needs a new version.
pub const VERSION: u32 = 1;

/// A display holds the canonical text of a result and, when known, its
/// details.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Display {
    /// The canonical plain text. It is always present and readable
    /// without the details.
    pub text: String,
    /// The typed details, or `None` when there are none this build can
    /// read.
    pub details: Option<Details>,
}

/// What a result is about and how its content is structured.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Details {
    /// The facts a client can show around the body.
    #[serde(default)]
    pub facts: Facts,
    /// The structured content.
    pub body: Body,
}

impl Details {
    /// Encodes the details with [`VERSION`].
    #[must_use]
    pub fn to_record(&self) -> Value {
        serde_json::json!({ "version": VERSION, "details": self })
    }

    /// Reads details encoded by [`Self::to_record`]. Another version, an
    /// unknown kind, incompatible fields and a body whose rows do not fit
    /// together all read as `None`, so the caller falls back to the
    /// canonical text. Unknown additional fields are ignored.
    #[must_use]
    pub fn from_record(record: &Value) -> Option<Self> {
        if record.get("version")?.as_u64()? != u64::from(VERSION) {
            return None;
        }
        let details = Self::deserialize(record.get("details")?).ok()?;
        details.body.is_consistent().then_some(details)
    }
}

/// Facts about a result, independent of its body.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    /// A short name for the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What the result is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
    /// Quantities worth showing beside the title, in display order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub counts: Vec<Count>,
    /// Short labels that qualify the result, in display order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub badges: Vec<Badge>,
    /// How the process behind the result ended, when there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<Exit>,
}

/// Something a result refers to. Naming a target neither opens nor
/// fetches it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    /// A file or directory.
    Path {
        /// The path as the host names it.
        path: String,
        /// The one-based line, when the result is about one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
    },
    /// A web address.
    Url {
        /// The address.
        url: String,
    },
}

/// One labelled quantity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Count {
    /// What is counted, such as `matches`.
    pub label: String,
    /// How many there are.
    pub value: u64,
}

/// One short label with a meaning.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Badge {
    /// The label.
    pub label: String,
    /// What the label means for the result.
    #[serde(default)]
    pub tone: Tone,
}

/// The meaning of a [`Badge`]. Each client chooses how it looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    /// Plain information.
    #[default]
    Neutral,
    /// Something went well.
    Success,
    /// Something needs attention.
    Warning,
    /// Something failed.
    Error,
}

/// How a process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Exit {
    /// It exited by itself.
    Exited {
        /// The exit code.
        code: i32,
    },
    /// A signal ended it.
    Signaled {
        /// The signal number.
        signal: i32,
    },
    /// It ran past its time limit.
    TimedOut,
    /// The user or the host stopped it.
    Cancelled,
}

/// The structured content of a result. The canonical text of the
/// [`Display`] says the same thing in plain words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Body {
    /// The canonical text is the content.
    Text {
        /// The language the text is written in, such as `rust`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    /// Changes to files.
    Diff {
        /// The changed files.
        files: Vec<FileDiff>,
    },
    /// A command, whose output is the canonical text.
    Run {
        /// The command line.
        command: String,
        /// The directory it ran in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    /// Items in order.
    List {
        /// The items.
        items: Vec<ListItem>,
    },
    /// Rows of cells under named columns.
    Table {
        /// The column names.
        columns: Vec<String>,
        /// The rows, each with one cell per column.
        rows: Vec<Vec<String>>,
    },
    /// A hierarchy, written as its rows from top to bottom.
    Tree {
        /// The rows. The first has depth zero, and each other row is at
        /// most one level deeper than the row before it.
        rows: Vec<TreeRow>,
    },
    /// An image held inline.
    Image(ToolMedia),
    /// Named values in order.
    KeyValue {
        /// The entries.
        entries: Vec<KeyValue>,
    },
}

impl Body {
    /// Whether table rows fill their columns and tree rows descend one
    /// level at a time, as the variants document.
    fn is_consistent(&self) -> bool {
        match self {
            Self::Table { columns, rows } => rows.iter().all(|row| row.len() == columns.len()),
            Self::Tree { rows } => {
                let mut deepest = 0;
                rows.iter().all(|row| {
                    let fits = row.depth <= deepest;
                    deepest = row.depth.saturating_add(1);
                    fits
                })
            }
            _ => true,
        }
    }
}

/// The changes to one file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    /// The path after the change.
    pub path: String,
    /// The path before the change, when the file was renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// The changed regions, in file order.
    pub hunks: Vec<Hunk>,
}

/// One changed region of a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hunk {
    /// The one-based line the region starts at before the change.
    pub old_start: u32,
    /// The one-based line the region starts at after the change.
    pub new_start: u32,
    /// The lines of the region, in order.
    pub lines: Vec<DiffLine>,
}

/// One line of a [`Hunk`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    /// What happened to the line.
    pub change: LineChange,
    /// The line without its line ending or a diff marker.
    pub text: String,
}

/// What a change did to a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineChange {
    /// The line is unchanged.
    Context,
    /// The line is new.
    Added,
    /// The line is gone.
    Removed,
}

/// One item of a [`Body::List`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListItem {
    /// The item.
    pub text: String,
    /// What the item refers to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
}

/// One row of a [`Body::Tree`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeRow {
    /// How many ancestors the row has.
    pub depth: u32,
    /// The row's own label.
    pub text: String,
    /// What the row refers to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
}

/// One entry of a [`Body::KeyValue`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyValue {
    /// The name.
    pub key: String,
    /// The value as plain text.
    pub value: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn record(body: &Value) -> Value {
        json!({ "version": VERSION, "details": { "body": body } })
    }

    #[test]
    fn version_one_records_keep_their_spelling() {
        let details = Details {
            facts: Facts {
                title: Some("Tests".into()),
                target: Some(Target::Path {
                    path: "src/lib.rs".into(),
                    line: Some(4),
                }),
                counts: vec![Count {
                    label: "passed".into(),
                    value: 12,
                }],
                badges: vec![Badge {
                    label: "slow".into(),
                    tone: Tone::Warning,
                }],
                exit: Some(Exit::Exited { code: 0 }),
            },
            body: Body::Run {
                command: "cargo test".into(),
                cwd: None,
            },
        };
        let written = json!({
            "version": 1,
            "details": {
                "facts": {
                    "title": "Tests",
                    "target": {"kind": "path", "path": "src/lib.rs", "line": 4},
                    "counts": [{"label": "passed", "value": 12}],
                    "badges": [{"label": "slow", "tone": "warning"}],
                    "exit": {"state": "exited", "code": 0},
                },
                "body": {"kind": "run", "command": "cargo test"},
            },
        });
        assert_eq!(details.to_record(), written);
        assert_eq!(Details::from_record(&written), Some(details));
    }

    #[test]
    fn unreadable_records_have_no_details() {
        let list = json!({"kind": "list", "items": []});
        assert!(Details::from_record(&record(&list)).is_some());
        for unreadable in [
            json!(null),
            json!([1, {"body": list}]),
            json!({"details": {"body": list}}),
            json!({"version": 2, "details": {"body": list}}),
            json!({"version": "1", "details": {"body": list}}),
            json!({"version": 1}),
            json!({"version": 1, "details": {}}),
            record(&json!({"kind": "hologram", "items": []})),
            record(&json!({"kind": "list", "items": "none"})),
        ] {
            assert_eq!(Details::from_record(&unreadable), None, "{unreadable}");
        }
    }

    #[test]
    fn a_tree_descends_one_level_at_a_time() {
        let tree = |depths: &[u32]| {
            let rows: Vec<_> = depths
                .iter()
                .map(|depth| json!({"depth": depth, "text": "row"}))
                .collect();
            Details::from_record(&record(&json!({"kind": "tree", "rows": rows})))
        };
        assert!(tree(&[0, 1, 2, 0, 1]).is_some());
        assert!(tree(&[1]).is_none());
        assert!(tree(&[0, 2]).is_none());
        assert!(tree(&[0, u32::MAX, u32::MAX]).is_none());
    }

    #[test]
    fn table_rows_fill_every_column() {
        let table = |row: Value| {
            let body = json!({"kind": "table", "columns": ["a", "b"], "rows": [row]});
            Details::from_record(&record(&body))
        };
        assert!(table(json!(["1", "2"])).is_some());
        assert!(table(json!(["1"])).is_none());
        assert!(table(json!(["1", "2", "3"])).is_none());
    }
}
