//! Each replacement publishes the response and its validator in one
//! rename. A reader holds the same file through conditional revalidation.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::{INDEX_MAX_BYTES, Index, lock::sha256_hex};

const HEADER_LIMIT: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    source: String,
    etag: Option<String>,
    body: String,
}

pub(super) struct Cache {
    dir: PathBuf,
    source: String,
}

pub(super) struct Cached {
    pub index: Index,
    pub etag: Option<String>,
    pub age: Duration,
    file: File,
}

impl Cached {
    /// Only the descriptor that supplied this tag may be marked fresh.
    /// A concurrent rename leaves its replacement untouched.
    pub fn revalidated(self) -> Index {
        let _ = self.file.set_modified(SystemTime::now());
        self.index
    }
}

impl Cache {
    pub fn new(dir: &Path, url: &str) -> Self {
        Self {
            dir: dir.to_owned(),
            source: sha256_hex(url.as_bytes()),
        }
    }

    fn path(&self) -> PathBuf {
        self.dir.join(format!("{}.index", self.source))
    }

    pub fn read(&self) -> Option<Cached> {
        let path = self.path();
        let file = match open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return self.legacy(),
            Err(_) => return None,
        };
        let bytes = read(&file, INDEX_MAX_BYTES + HEADER_LIMIT as u64 + 1)?;
        let end = bytes.iter().position(|b| *b == b'\n')?;
        if end > HEADER_LIMIT {
            return None;
        }
        let header: Header = serde_json::from_slice(&bytes[..end]).ok()?;
        let body = &bytes[end + 1..];
        if header.source != self.source
            || body.len() as u64 > INDEX_MAX_BYTES
            || header.body != sha256_hex(body)
        {
            return None;
        }
        let index = Index::parse(body).ok()?;
        let age = file
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .unwrap_or(Duration::MAX);
        Some(Cached {
            index,
            etag: header.etag,
            age,
            file,
        })
    }

    /// Old two-file caches have no trustworthy validator or freshness.
    /// Retain their body only as an offline fallback during an upgrade.
    fn legacy(&self) -> Option<Cached> {
        let file = File::open(self.dir.join(format!("{}.json", &self.source[..16]))).ok()?;
        let index = Index::parse(&read(&file, INDEX_MAX_BYTES)?).ok()?;
        Some(Cached {
            index,
            etag: None,
            age: Duration::MAX,
            file,
        })
    }

    /// The single header line preserves opaque entity tags and the original
    /// body remains subject to the registry's size and schema checks.
    pub fn store(&self, bytes: &[u8], etag: Option<String>) {
        let header = Header {
            source: self.source.clone(),
            etag,
            body: sha256_hex(bytes),
        };
        let Ok(mut record) = serde_json::to_vec(&header) else {
            return;
        };
        if record.len() > HEADER_LIMIT || bytes.len() as u64 > INDEX_MAX_BYTES {
            return;
        }
        record.push(b'\n');
        record.extend_from_slice(bytes);
        if fs::create_dir_all(&self.dir).is_ok() {
            let _ = kage_core::fsutil::atomic_write(&self.path(), &record);
        }
    }
}

/// Windows needs write access to update the last modification time.
/// A read-only cache still serves offline requests.
fn open(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    if let Ok(file) = File::options().read(true).write(true).open(path) {
        return Ok(file);
    }
    File::open(path)
}

fn read(file: &File, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    const URL: &str = "https://registry.invalid/";

    fn body(id: &str) -> Vec<u8> {
        serde_json::to_vec(
            &serde_json::json!({"schema":2,"base":"https://raw.invalid","commit":id,"packages":{}}),
        )
        .unwrap()
    }

    #[test]
    fn readers_never_mix_publications_while_writers_race() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::new(root.path(), URL);
        cache.store(&body("initial"), Some("initial".into()));
        let barrier = Barrier::new(3);
        std::thread::scope(|scope| {
            for id in ["first", "second"] {
                let start = &barrier;
                let cache = &cache;
                scope.spawn(move || {
                    let bytes = body(id);
                    for _ in 0..10 {
                        start.wait();
                        cache.store(&bytes, Some(id.into()));
                    }
                });
            }
            let mut entries = Vec::new();
            for _ in 0..10 {
                barrier.wait();
                entries.push(cache.read());
            }
            for entry in entries {
                let cached = entry.unwrap();
                assert_eq!(cached.etag.as_deref(), Some(cached.index.commit.as_str()));
            }
        });
    }

    #[test]
    fn a_wrong_source_or_incomplete_record_cannot_supply_a_validator() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::new(root.path(), URL);
        let other = Cache::new(root.path(), "https://other.invalid/");
        cache.store(&body("a"), Some("tag".into()));
        let mut bytes = fs::read(cache.path()).unwrap();
        fs::write(other.path(), &bytes).unwrap();
        assert!(other.read().is_none());
        bytes.truncate(bytes.len() / 2);
        fs::write(root.path().join(".unpublished.tmp"), &bytes).unwrap();
        assert_eq!(cache.read().unwrap().index.commit, "a");
        fs::write(cache.path(), &bytes).unwrap();
        assert!(cache.read().is_none());
    }

    #[test]
    fn valid_json_from_a_different_generation_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::new(root.path(), URL);
        cache.store(&body("a"), Some("tag".into()));
        let mut bytes = fs::read(cache.path()).unwrap();
        bytes.truncate(bytes.iter().position(|b| *b == b'\n').unwrap() + 1);
        bytes.extend(body("b"));
        fs::write(cache.path(), &bytes).unwrap();
        assert!(cache.read().is_none());
    }

    #[test]
    fn revalidation_refreshes_only_the_open_generation() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::new(root.path(), URL);
        cache.store(&body("a"), Some("one".into()));
        let file = File::options().write(true).open(cache.path()).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        drop(file);
        let entry = cache.read().unwrap();
        assert!(entry.age > crate::INDEX_TTL);
        assert_eq!(entry.revalidated().commit, "a");
        assert!(cache.read().unwrap().age < crate::INDEX_TTL);
    }
}
