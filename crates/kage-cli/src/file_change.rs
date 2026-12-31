//! What a waiting `edit` or `write` call would change in its file.
//!
//! The engine reads the file once, when it asks, so every client shows
//! the same change and none of them needs the file itself.

use std::path::Path;

use kage_core::diff::{EditDiff, EditSide};
use kage_core::permissions::named_path;
use kage_core::protocol::FileChange;
use serde_json::Value;

/// Largest file read to show a change to it.
const MAX_FILE: u64 = 10 * 1024 * 1024;

/// What the call of `tool` with `input` would change in the file it names,
/// for a run in `workdir`. `None` for a call that changes no existing file
/// and for one the tool refuses anyway.
pub(crate) fn of_call(workdir: &Path, tool: &str, input: &Value) -> Option<FileChange> {
    if !matches!(tool, "edit" | "write") {
        return None;
    }
    let path = named_path(input)?;
    let file = kage_tools::resolve_reachable(workdir, Path::new(path)).ok()?;
    let known = std::fs::metadata(&file).ok()?;
    if !known.is_file() {
        return None;
    }
    if tool == "write" && input.get("overwrite").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let old = if known.len() > MAX_FILE {
        Err("is too large to compare")
    } else {
        std::fs::read_to_string(&file).map_err(|error| match error.kind() {
            std::io::ErrorKind::InvalidData => "is not text",
            _ => "could not be read",
        })
    };
    Some(match old {
        Ok(old) => change(path, tool, input, &old),
        Err(why) => note(format!(
            "{path} {why}, so kage cannot show what this call changes."
        )),
    })
}

/// The change to the text `old` of the file at `path`.
fn change(path: &str, tool: &str, input: &Value, old: &str) -> FileChange {
    let mut endings = None;
    let diff = if tool == "write" {
        let new = input.get("content").and_then(Value::as_str);
        let new = new.unwrap_or_default();
        endings = line_endings(path, old, new);
        EditDiff::from_texts(old, new)
    } else {
        match EditDiff::from_file(input, old, EditSide::Before) {
            Some(diff) => diff,
            None => return note(format!("The text to replace is not in {path}.")),
        }
    };
    if diff.is_empty() {
        if let Some(endings) = endings {
            return note(endings);
        }
        return note(format!("This call leaves the text of {path} as it is."));
    }
    let unified = diff.unified(path);
    if unified.len() > kage_core::MAX_TOOL_RESULT_BYTES {
        return note(format!(
            "The change to {path} is too large to show: {} lines added, {} removed.",
            diff.added, diff.removed
        ));
    }
    FileChange {
        diff: Some(unified),
        note: endings,
    }
}

/// What writing `new` over the text `old` does to the line endings of the
/// file at `path`, which a diff does not show.
fn line_endings(path: &str, old: &str, new: &str) -> Option<String> {
    let crlf = |text: &str| text.contains('\n').then(|| text.contains("\r\n"));
    match (crlf(old)?, crlf(new)?) {
        (true, false) => Some(format!(
            "The line endings of {path} change from CRLF to LF."
        )),
        (false, true) => Some(format!(
            "The line endings of {path} change from LF to CRLF."
        )),
        _ => None,
    }
}

/// A change without lines to show, and why.
fn note(text: String) -> FileChange {
    FileChange {
        diff: None,
        note: Some(text),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_overwrite_shows_only_the_lines_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\r\ntwo\r\nthree\r\n").unwrap();
        let write = |content: &str, overwrite: bool| {
            let input = json!({ "path": "a.txt", "content": content, "overwrite": overwrite });
            of_call(dir.path(), "write", &input)
        };
        let change = write("one\r\n2\r\nthree\r\n", true).unwrap();
        let diff = EditDiff::from_change(&change);
        assert_eq!((diff.added, diff.removed), (1, 1));
        assert_eq!(diff.note, None);
        assert_eq!(write("x", false), None, "the tool refuses it");
    }

    #[test]
    fn an_overwrite_says_when_it_changes_the_line_endings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\r\ntwo\r\n").unwrap();
        let write = |content: &str| {
            let input = json!({ "filePath": "a.txt", "content": content, "overwrite": true });
            EditDiff::from_change(&of_call(dir.path(), "write", &input).unwrap())
        };
        let said = Some("The line endings of a.txt change from CRLF to LF.");
        let same = write("one\ntwo\n");
        assert_eq!((same.is_empty(), same.note.as_deref()), (true, said));
        let other = write("one\n2\n");
        assert_eq!((other.is_empty(), other.note.as_deref()), (false, said));
    }

    #[test]
    fn a_file_without_text_to_compare_says_why() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), [0xff, 0xfe, 0x00]).unwrap();
        let input = json!({ "path": "a.bin", "content": "x", "overwrite": true });
        let note = of_call(dir.path(), "write", &input).unwrap().note.unwrap();
        assert!(note.contains("a.bin is not text"), "{note}");
        let input = json!({ "path": "new.txt", "content": "x", "overwrite": true });
        assert_eq!(of_call(dir.path(), "write", &input), None);
    }
}
