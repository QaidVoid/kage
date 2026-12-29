//! Bounded source reads for platforms without `openat2`.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use super::snapshot::read_bounded;

type Failure = &'static str;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Stamp {
    identity: (u64, u64),
    len: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    pub(super) fn identity(self) -> (u64, u64) {
        self.identity
    }
}

/// Reads files below one resolved directory. A link that leads out of it
/// is refused. A path swapped between the check and the read is caught
/// by the caller, which reads every source again after evaluating it.
pub(super) struct Reader {
    root: PathBuf,
}

impl Reader {
    pub(super) fn new(root: &Path) -> Result<Self, Failure> {
        if !root.is_absolute() || root.parent().is_none() {
            return Err("invalid-root");
        }
        let root = root.canonicalize().map_err(|_| "root-open")?;
        if !root.is_dir() {
            return Err("root-open");
        }
        Ok(Self { root })
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "shares its signature with the Linux reader"
    )]
    pub(super) fn identity(&self) -> Result<(u64, u64), Failure> {
        Ok(path_identity(&self.root))
    }

    pub(super) fn read(&self, relative: &Path, limit: usize) -> Result<(String, Stamp), Failure> {
        let path = self
            .root
            .join(relative)
            .canonicalize()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => "source-missing",
                _ => "source-open",
            })?;
        if !path.starts_with(&self.root) {
            return Err("source-outside-root");
        }
        if !path.is_file() {
            return Err("not-regular");
        }
        let file = File::open(&path).map_err(|_| "source-open")?;
        let meta = file.metadata().map_err(|_| "source-stat")?;
        if meta.len() > limit as u64 {
            return Err("byte-limit");
        }
        let body = read_bounded(&file, limit)?;
        let text = String::from_utf8(body).map_err(|_| "source-utf8")?;
        let stamp = Stamp {
            identity: path_identity(&path),
            len: meta.len(),
            modified: meta.modified().ok(),
        };
        Ok((text, stamp))
    }
}

/// Stands in for a device and inode pair, which `std` exposes on Unix only.
fn path_identity(path: &Path) -> (u64, u64) {
    let hash = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let word = |at: usize| {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&hash[at..at + 8]);
        u64::from_le_bytes(bytes)
    };
    (word(0), word(8))
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn reads_stay_below_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("in.stav"), "inside").unwrap();
        fs::write(dir.path().join("out.stav"), "outside").unwrap();
        symlink("../out.stav", root.join("link.stav")).unwrap();
        let reader = Reader::new(&root).unwrap();
        let code = |path: &str, limit| reader.read(Path::new(path), limit).unwrap_err();
        assert_eq!(reader.read(Path::new("in.stav"), 6).unwrap().0, "inside");
        assert_eq!(code("in.stav", 5), "byte-limit");
        assert_eq!(code("link.stav", 64), "source-outside-root");
        assert_eq!(code("../out.stav", 64), "source-outside-root");
        assert_eq!(code("absent.stav", 64), "source-missing");
    }
}
