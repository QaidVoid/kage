//! Reproduce the dormant Stav compiler references without opening any package.

use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use kage_plugin::typed_input::api::Profile;

const REFERENCES: [(&str, Profile); 2] = [
    ("descriptor-v1.stav", Profile::DescriptorV1),
    ("extension-v1.stav", Profile::ExtensionV1),
];

/// Regenerate the two static compiler references, or verify the exact bytes.
///
/// # Errors
///
/// Returns an error if a reference cannot be rendered or compared, a path
/// is not a regular file or directory as appropriate, or a write fails.
pub(super) fn run(check: bool) -> Result<PathBuf, String> {
    let dir = reference_dir(&super::workspace_root())?;
    run_at(&dir, check)?;
    Ok(dir)
}

fn reference_dir(workspace: &Path) -> Result<PathBuf, String> {
    let mut dir = workspace.to_path_buf();
    for part in ["xtask", "fixtures", "stav-reference"] {
        dir.push(part);
        ordinary_dir(&dir)?;
    }
    Ok(dir)
}

fn ordinary_dir(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|err| io_error("inspect", path, &err))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a regular directory", path.display()));
    }
    Ok(())
}

fn run_at(dir: &Path, check: bool) -> Result<(), String> {
    ordinary_dir(dir)?;
    let mut outputs = Vec::new();
    // Inspect both destinations before generation can replace either.
    for (name, profile) in REFERENCES {
        let path = dir.join(name);
        let text = profile
            .interface()
            .map_err(|err| format!("render {name}: {}", err.code()))?;
        let current = compare(&path, text.as_bytes())?;
        outputs.push((path, text, current));
    }
    for (path, text, current) in outputs {
        if current == Some(true) {
            continue;
        }
        if check {
            let state = if current.is_none() {
                "is missing"
            } else {
                "is out of date"
            };
            return Err(format!(
                "{} {state}; run `cargo xtask gen-stav-reference`",
                path.display()
            ));
        }
        kage_core::fsutil::atomic_write(&path, text.as_bytes())
            .map_err(|err| io_error("write", &path, &err))?;
    }
    Ok(())
}

fn compare(path: &Path, expected: &[u8]) -> Result<Option<bool>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_error("inspect", path, &err)),
    };
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let length = expected.len() as u64;
    if meta.len() != length {
        return Ok(Some(false));
    }
    let file = fs::File::open(path).map_err(|err| io_error("read", path, &err))?;
    let mut actual = Vec::new();
    file.take(length.saturating_add(1))
        .read_to_end(&mut actual)
        .map_err(|err| io_error("read", path, &err))?;
    Ok(Some(actual == expected))
}

fn io_error(op: &str, path: &Path, err: &io::Error) -> String {
    format!("{op} {}: {err}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_references_match_the_pinned_compiler() {
        let dir = run(true).unwrap();
        for (name, profile) in REFERENCES {
            let committed = fs::read_to_string(dir.join(name)).unwrap();
            profile.check_interface(&committed).unwrap();
        }
    }

    #[test]
    fn generation_is_deterministic_and_only_writes_the_two_references() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let note = first.path().join("README.md");
        fs::write(&note, b"handwritten note\n").unwrap();
        run_at(first.path(), false).unwrap();
        run_at(second.path(), false).unwrap();
        for (name, profile) in REFERENCES {
            let rendered = profile.interface().unwrap().into_bytes();
            assert_eq!(fs::read(first.path().join(name)).unwrap(), rendered);
            assert_eq!(fs::read(second.path().join(name)).unwrap(), rendered);
        }
        let example = first.path().join(REFERENCES[0].0);
        let before = fs::metadata(&example).unwrap().modified().unwrap();
        run_at(first.path(), false).unwrap();
        assert_eq!(fs::metadata(&example).unwrap().modified().unwrap(), before);
        assert_eq!(fs::read(note).unwrap(), b"handwritten note\n");
        assert_eq!(fs::read_dir(first.path()).unwrap().count(), 3);
    }

    #[test]
    fn check_rejects_missing_and_valid_but_drifted_files_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let err = run_at(dir.path(), true).unwrap_err();
        assert!(err.contains("descriptor-v1.stav") && err.contains("missing"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        run_at(dir.path(), false).unwrap();
        let descriptor = dir.path().join(REFERENCES[0].0);
        let extension = dir.path().join(REFERENCES[1].0);
        let good = fs::read(&descriptor).unwrap();
        let drift = fs::read_to_string(&extension)
            .unwrap()
            .replace("List<StatusEffect>", "List<CommandEffect>");
        fs::write(&extension, &drift).unwrap();
        let err = run_at(dir.path(), true).unwrap_err();
        assert!(err.contains("extension-v1.stav") && err.contains("out of date"));
        assert_eq!(fs::read_to_string(&extension).unwrap(), drift);
        assert_eq!(fs::read(&descriptor).unwrap(), good);
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_references_and_parent_aliases_are_rejected() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("untouched");
        fs::write(&target, b"leave this alone").unwrap();
        symlink(&target, dir.path().join(REFERENCES[1].0)).unwrap();
        for check in [true, false] {
            let err = run_at(dir.path(), check).unwrap_err();
            assert!(err.contains("extension-v1.stav") && err.contains("not a regular file"));
        }
        assert!(!dir.path().join(REFERENCES[0].0).exists());
        assert_eq!(fs::read(target).unwrap(), b"leave this alone");

        let xtask = dir.path().join("xtask");
        fs::create_dir(&xtask).unwrap();
        symlink(outside.path(), xtask.join("fixtures")).unwrap();
        assert!(
            reference_dir(dir.path())
                .unwrap_err()
                .contains("not a regular directory")
        );
    }
}
