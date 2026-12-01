//! `check-workflows`: keep the release and nightly pipelines in step.
//!
//! Both build the desktop bundle in an Arch container and slim the same
//! graphics stack afterwards. A package present in one list and missing
//! from the other lets one channel build and the other fail, so this
//! gate compares the lists and names the difference.

use std::path::Path;

/// The workflow file that builds a tagged release.
const RELEASE: &str = ".github/workflows/release.yml";

/// The workflow file that rebuilds the nightly release.
const NIGHTLY: &str = ".github/workflows/nightly.yml";

/// The line that opens a slimmed package list.
const LIST_OPEN: &str = "for pkg in ";

/// The text that closes a slimmed package list on the same line.
const LIST_CLOSE: &str = "; do";

/// Fail when the release and nightly workflows install different
/// debloated desktop packages.
///
/// # Errors
///
/// Returns an error when a workflow cannot be read, carries no package
/// list or more than one, or the two lists differ.
pub fn run() -> Result<(), String> {
    let root = crate::workspace_root();
    let release = packages(&root.join(RELEASE))?;
    let nightly = packages(&root.join(NIGHTLY))?;
    compare(&release, &nightly)
}

/// Report the two package lists when they are not identical.
fn compare(release: &[String], nightly: &[String]) -> Result<(), String> {
    if release == nightly {
        return Ok(());
    }
    Err(format!(
        "the desktop package lists differ:\n  {RELEASE}: {}\n  {NIGHTLY}: {}",
        release.join(" "),
        nightly.join(" ")
    ))
}

/// The packages named by the single `for pkg in ...; do` line in
/// `path`.
fn packages(path: &Path) -> Result<Vec<String>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut lists = text.lines().filter_map(|line| {
        let rest = line.trim().strip_prefix(LIST_OPEN)?;
        let rest = rest.strip_suffix(LIST_CLOSE)?;
        Some(rest.split_whitespace().map(str::to_owned).collect())
    });
    let list = lists
        .next()
        .ok_or_else(|| format!("{} has no package list", path.display()))?;
    if lists.next().is_some() {
        return Err(format!("{} has more than one package list", path.display()));
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_workflows_slim_the_same_packages() {
        run().expect("the release and nightly package lists match");
    }

    #[test]
    fn a_missing_list_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nightly.yml");
        std::fs::write(&path, "name: nightly\n").unwrap();
        let err = packages(&path).unwrap_err();
        assert!(err.contains("no package list"), "{err}");
    }

    #[test]
    fn a_difference_is_reported() {
        let release = ["mesa-nano".to_owned()];
        let nightly = ["mesa-nano".to_owned(), "llvm-libs-nano".to_owned()];
        let err = compare(&release, &nightly).unwrap_err();
        assert!(err.contains(NIGHTLY), "{err}");
        assert!(err.contains("llvm-libs-nano"), "{err}");
    }
}
