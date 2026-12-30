//! The values a package keeps between runs, in one Stav file of its own.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use kage_core::{data, fsutil};
use serde::{Deserialize, Serialize};

const SCHEMA: &str = include_str!("store.stav");
const VERSION: i64 = 1;

/// The largest file a package may fill.
const BYTES: usize = 1024 * 1024;

/// How long a write waits for another process that holds the file.
const LOCK_WAIT: Duration = Duration::from_secs(2);

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    version: i64,
    values: BTreeMap<String, String>,
}

/// The values in the file at `path`, which are none when there is no
/// file.
pub(super) fn load(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(format!("store: {}: {error}", path.display())),
    };
    let stored: Stored =
        data::read(SCHEMA, &text).map_err(|error| format!("store: {}: {error}", path.display()))?;
    if stored.version != VERSION {
        return Err(format!(
            "store: {} is version {}, and this kage reads {VERSION}",
            path.display(),
            stored.version
        ));
    }
    Ok(stored.values)
}

/// Set `name` to `value`, or drop it when `value` is `None`. Several
/// processes may do this at once without losing a value.
pub(super) fn set(path: &Path, name: &str, value: Option<String>) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("store: {}: {error}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("stav.lock"))
        .map_err(failed)?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::Error(error)) => return Err(failed(error)),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() >= deadline => {
                return Err("store: another kage holds it".to_owned());
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    let mut values = load(path)?;
    match value {
        Some(value) => values.insert(name.to_owned(), value),
        None => values.remove(name),
    };
    let version = VERSION;
    let text = data::render(SCHEMA, &Stored { version, values })
        .map_err(|error| format!("store: {error}"))?;
    if text.len() > BYTES {
        return Err(format!("store: more than {BYTES} bytes"));
    }
    fsutil::atomic_write_private(path, text.as_bytes()).map_err(failed)
}
