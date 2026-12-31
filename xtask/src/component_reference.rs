//! Generate the Stav prelude and the Markdown page of the built-in
//! components.
//!
//! The component catalog is private to the `kage` binary, so the text
//! comes from a `kage` that Cargo builds from this workspace first. No
//! other binary can stand in for it, however recent it looks.

use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A file generated from the component catalog.
#[derive(Clone, Copy, Debug)]
pub(super) enum Output {
    /// The Stav prelude.
    Prelude,
    /// The Markdown page.
    Docs,
}

impl Output {
    /// The `cargo xtask` command that generates the file.
    pub(super) fn command(self) -> &'static str {
        match self {
            Self::Prelude => "gen-component-prelude",
            Self::Docs => "gen-component-docs",
        }
    }

    /// The directories that lead to the file from the workspace, and its
    /// name.
    fn location(self) -> (&'static [&'static str], &'static str) {
        match self {
            Self::Prelude => (&["xtask", "fixtures", "stav-reference"], "components.stav"),
            Self::Docs => (&["docs", "reference"], "components.md"),
        }
    }

    /// The name `kage` knows the file by.
    fn format(self) -> &'static str {
        match self {
            Self::Prelude => "stav",
            Self::Docs => "markdown",
        }
    }
}

/// Regenerate one file, or with `check` compare its exact bytes without
/// writing.
///
/// # Errors
///
/// Returns an error if `kage` does not build or refuses its catalog, the
/// path leads through anything but directories and a regular file or changes
/// meanwhile, the write fails, or a checked file is missing or differs.
pub(super) fn run(output: Output, check: bool) -> Result<PathBuf, String> {
    let root = super::workspace_root();
    run_at(&root, output, check, || render(&root, output))
}

/// Rendering can take minutes, so the destination is inspected only once
/// the text is there.
fn run_at(
    root: &Path,
    output: Output,
    check: bool,
    render: impl FnOnce() -> Result<String, String>,
) -> Result<PathBuf, String> {
    let text = render()?;
    let destination = Destination::open(root, output)?;
    let current = destination.read()?;
    destination.confirm(root, output)?;
    let state = match current {
        Some(bytes) if bytes == text.as_bytes() => return Ok(destination.path),
        Some(_) => "is out of date",
        None => "is missing",
    };
    if check {
        return Err(format!(
            "{} {state}. Run `cargo xtask {}` to regenerate it.",
            destination.path.display(),
            output.command()
        ));
    }
    destination.publish(&text)?;
    Ok(destination.path)
}

/// A generated file, reached from the workspace without following a link.
///
/// On Linux its directory stays open and every access goes through it, so a
/// directory that is replaced later cannot redirect one. Other platforms
/// have no such path to an open directory. They use the ordinary path, and a
/// replacement right after [`Destination::confirm`] goes unnoticed there.
struct Destination {
    /// The path that messages show.
    path: PathBuf,
    /// The path that every access uses.
    entry: PathBuf,
    /// The directory that `entry` goes through.
    #[cfg(target_os = "linux")]
    dir: fs::File,
}

impl Destination {
    #[cfg(target_os = "linux")]
    fn open(root: &Path, output: Output) -> Result<Self, String> {
        let (parts, name) = output.location();
        let mut path = root.to_path_buf();
        let mut dir = fs::File::open(root).map_err(|err| io_error("open", root, &err))?;
        for part in parts {
            path.push(part);
            let entry = beneath(&dir, part);
            let found = inspect_dir(&entry, &path)?;
            dir = open_inspected(&entry, &path, &found)?;
        }
        path.push(name);
        Ok(Self {
            path,
            entry: beneath(&dir, name),
            dir,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn open(root: &Path, output: Output) -> Result<Self, String> {
        let (parts, name) = output.location();
        let mut path = root.to_path_buf();
        for part in parts {
            path.push(part);
            inspect_dir(&path, &path)?;
        }
        path.push(name);
        Ok(Self {
            entry: path.clone(),
            path,
        })
    }

    /// Refuse a path that no longer leads to the opened directory.
    #[cfg(target_os = "linux")]
    fn confirm(&self, root: &Path, output: Output) -> Result<(), String> {
        let now = Self::open(root, output)?;
        let inspect = |dir: &fs::File| {
            dir.metadata()
                .map_err(|err| io_error("inspect", &self.path, &err))
        };
        if same_entry(&inspect(&self.dir)?, &inspect(&now.dir)?) {
            Ok(())
        } else {
            Err(changed(&self.path))
        }
    }

    /// Refuse a path that no longer leads through directories only.
    #[cfg(not(target_os = "linux"))]
    fn confirm(&self, root: &Path, output: Output) -> Result<(), String> {
        let now = Self::open(root, output)?;
        if now.path == self.path {
            Ok(())
        } else {
            Err(changed(&self.path))
        }
    }

    /// The bytes of the file, or `None` when nothing is there. Anything but
    /// a regular file is refused.
    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        let found = match fs::symlink_metadata(&self.entry) {
            Ok(found) => found,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_error("inspect", &self.path, &err)),
        };
        if !found.is_file() {
            return Err(format!("{} is not a regular file", self.path.display()));
        }
        let mut file = open_inspected(&self.entry, &self.path, &found)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| io_error("read", &self.path, &err))?;
        Ok(Some(bytes))
    }

    fn publish(&self, text: &str) -> Result<(), String> {
        kage_core::fsutil::atomic_write_entry(&self.entry, text.as_bytes())
            .map_err(|err| io_error("write", &self.path, &err))
    }
}

/// The path of `name` in the open directory `dir`, wherever that is now.
#[cfg(target_os = "linux")]
fn beneath(dir: &fs::File, name: &str) -> PathBuf {
    use std::os::fd::AsRawFd as _;

    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name)
}

/// Refuse an `entry` that is not itself a directory, such as a link to one.
fn inspect_dir(entry: &Path, path: &Path) -> Result<fs::Metadata, String> {
    let found = fs::symlink_metadata(entry).map_err(|err| io_error("inspect", path, &err))?;
    if found.is_dir() {
        Ok(found)
    } else {
        Err(format!("{} is not a regular directory", path.display()))
    }
}

/// Open `entry` if it still is what `found` describes. A link that took its
/// place leads to something else.
fn open_inspected(entry: &Path, path: &Path, found: &fs::Metadata) -> Result<fs::File, String> {
    let file = fs::File::open(entry).map_err(|err| io_error("open", path, &err))?;
    let opened = file
        .metadata()
        .map_err(|err| io_error("inspect", path, &err))?;
    if same_entry(found, &opened) {
        Ok(file)
    } else {
        Err(changed(path))
    }
}

#[cfg(unix)]
fn same_entry(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// The standard library offers no stable file identity here, so only the
/// kind is compared.
#[cfg(not(unix))]
fn same_entry(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.file_type() == b.file_type()
}

fn changed(path: &Path) -> String {
    format!(
        "{} was replaced during generation. Run the command again.",
        path.display()
    )
}

fn io_error(op: &str, path: &Path, err: &io::Error) -> String {
    format!("{op} {}: {err}", path.display())
}

/// Build and run this workspace's `kage` with the Cargo that runs xtask.
fn render(root: &Path, output: Output) -> Result<String, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let child = Command::new(cargo)
        .args(["run", "--locked", "--quiet", "-p", "kage-cli"])
        .args(["--bin", "kage", "--", "__component-reference"])
        .arg(output.format())
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|err| format!("run cargo: {err}"))?;
    if !child.status.success() {
        return Err(format!("kage did not render the file: {}", child.status));
    }
    accept(child.stdout)
}

/// The text `kage` printed, unless it cannot be a generated file.
fn accept(stdout: Vec<u8>) -> Result<String, String> {
    let text = String::from_utf8(stdout).map_err(|err| format!("kage printed no text: {err}"))?;
    if text.is_ascii() && text.ends_with('\n') {
        Ok(text)
    } else {
        Err("kage printed an incomplete or non-ASCII file".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUTS: [Output; 2] = [Output::Prelude, Output::Docs];

    /// A workspace with the directories of both files and neither file.
    fn workspace() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for output in OUTPUTS {
            fs::create_dir_all(directory(root.path(), output)).unwrap();
        }
        root
    }

    fn directory(root: &Path, output: Output) -> PathBuf {
        root.join(output.location().0.iter().collect::<PathBuf>())
    }

    fn file(root: &Path, output: Output) -> PathBuf {
        directory(root, output).join(output.location().1)
    }

    /// Generates or checks a file whose rendered text is `new`.
    fn generate(root: &Path, output: Output, check: bool) -> Result<PathBuf, String> {
        run_at(root, output, check, || Ok("new\n".to_owned()))
    }

    #[test]
    fn check_reports_a_missing_or_changed_file_without_writing() {
        let root = workspace();
        for output in OUTPUTS {
            let path = file(root.path(), output);
            let command = format!("cargo xtask {}", output.command());
            let shown = path.display().to_string();

            let err = generate(root.path(), output, true).unwrap_err();
            assert!(err.contains(&shown) && err.contains("missing") && err.contains(&command));
            assert!(!path.exists());

            fs::write(&path, "old\n").unwrap();
            let err = generate(root.path(), output, true).unwrap_err();
            assert!(err.contains(&shown) && err.contains("out of date") && err.contains(&command));
            assert_eq!(fs::read(&path).unwrap(), b"old\n");
        }
    }

    #[test]
    fn regenerating_one_file_repairs_it_and_leaves_the_other() {
        for (output, other) in [
            (Output::Prelude, Output::Docs),
            (Output::Docs, Output::Prelude),
        ] {
            let root = workspace();
            let path = file(root.path(), output);
            let untouched = file(root.path(), other);
            fs::write(&path, "old\n").unwrap();
            fs::write(&untouched, "old\n").unwrap();

            assert_eq!(generate(root.path(), output, false).unwrap(), path);
            assert_eq!(fs::read(&path).unwrap(), b"new\n");
            generate(root.path(), output, true).unwrap();
            assert_eq!(fs::read(&untouched).unwrap(), b"old\n");
            assert!(generate(root.path(), other, true).is_err());
            assert_eq!(
                fs::read_dir(directory(root.path(), output))
                    .unwrap()
                    .count(),
                1
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_in_the_way_are_refused() {
        use std::os::unix::fs::symlink;

        for output in OUTPUTS {
            let root = workspace();
            let outside = tempfile::tempdir().unwrap();
            let target = outside.path().join("untouched");
            fs::write(&target, "old\n").unwrap();
            symlink(&target, file(root.path(), output)).unwrap();
            let linked = tempfile::tempdir().unwrap();
            let first = output.location().0[0];
            symlink(root.path().join(first), linked.path().join(first)).unwrap();

            for check in [true, false] {
                let err = generate(root.path(), output, check).unwrap_err();
                assert!(err.contains("not a regular file"), "{err}");
                let err = generate(linked.path(), output, check).unwrap_err();
                assert!(err.contains("not a regular directory"), "{err}");
            }
            assert_eq!(fs::read(&target).unwrap(), b"old\n");
        }
    }

    /// Moves the directory of `output` away, puts a link to `outside` in its
    /// place and returns where the directory is now.
    #[cfg(unix)]
    fn redirect(root: &Path, output: Output, outside: &Path) -> PathBuf {
        let moved = root.join("moved");
        let dir = directory(root, output);
        fs::rename(&dir, &moved).unwrap();
        std::os::unix::fs::symlink(outside, &dir).unwrap();
        moved
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_replaced_while_rendering_is_refused() {
        for output in OUTPUTS {
            for (check, elsewhere) in [(true, "new\n"), (false, "old\n")] {
                let root = workspace();
                let outside = tempfile::tempdir().unwrap();
                let name = output.location().1;
                fs::write(file(root.path(), output), "old\n").unwrap();
                fs::write(outside.path().join(name), elsewhere).unwrap();

                let err = run_at(root.path(), output, check, || {
                    redirect(root.path(), output, outside.path());
                    Ok("new\n".to_owned())
                })
                .unwrap_err();

                assert!(err.contains("not a regular directory"), "{err}");
                let redirected = fs::read_to_string(outside.path().join(name)).unwrap();
                assert_eq!(redirected, elsewhere);
                let original = root.path().join("moved").join(name);
                assert_eq!(fs::read(original).unwrap(), b"old\n");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_opened_directory_cannot_be_redirected() {
        for output in OUTPUTS {
            let root = workspace();
            let outside = tempfile::tempdir().unwrap();
            let name = output.location().1;
            fs::write(file(root.path(), output), "old\n").unwrap();
            fs::write(outside.path().join(name), "elsewhere\n").unwrap();

            let destination = Destination::open(root.path(), output).unwrap();
            let moved = redirect(root.path(), output, outside.path());
            assert_eq!(destination.read().unwrap().as_deref(), Some(&b"old\n"[..]));
            assert!(destination.confirm(root.path(), output).is_err());
            destination.publish("new\n").unwrap();
            assert_eq!(fs::read(moved.join(name)).unwrap(), b"new\n");
            let redirected = fs::read(outside.path().join(name)).unwrap();
            assert_eq!(redirected, b"elsewhere\n");

            let dir = directory(root.path(), output);
            fs::remove_file(&dir).unwrap();
            fs::create_dir(&dir).unwrap();
            let err = destination.confirm(root.path(), output).unwrap_err();
            assert!(err.contains("was replaced"), "{err}");
        }
    }

    #[test]
    fn output_that_is_no_generated_file_is_refused() {
        assert_eq!(accept(b"text\n".to_vec()).as_deref(), Ok("text\n"));
        for bytes in [&b""[..], b"cut off", b"caf\xc3\xa9\n", b"\xff\n"] {
            assert!(accept(bytes.to_vec()).is_err(), "{bytes:?}");
        }
    }
}
