//! Calls that only look around, which a client folds into one row.

/// Whether tool `name` only reads local files, so a run of its calls folds
/// into one row.
#[must_use]
pub fn is_exploring(name: &str) -> bool {
    matches!(name, "read" | "ls" | "find" | "grep")
}

/// The counts the row for calls of `tools` shows, such as `2 files, 1
/// search`.
#[must_use]
pub fn summary<'a>(tools: impl IntoIterator<Item = &'a str>) -> String {
    let (mut files, mut folders, mut searches) = (0, 0, 0);
    for tool in tools {
        match tool {
            "read" => files += 1,
            "ls" => folders += 1,
            "find" | "grep" => searches += 1,
            _ => {}
        }
    }
    [
        (files, "file", "files"),
        (folders, "directory", "directories"),
        (searches, "search", "searches"),
    ]
    .into_iter()
    .filter(|(count, ..)| *count > 0)
    .map(|(count, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
    .collect::<Vec<_>>()
    .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_counts_each_kind_of_call() {
        assert_eq!(summary(["read", "grep"]), "1 file, 1 search");
        assert_eq!(
            summary(["read", "find", "ls", "read", "grep", "ls"]),
            "2 files, 2 directories, 2 searches"
        );
    }
}
