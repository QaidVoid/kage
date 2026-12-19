//! Keep the original logical lock name and bind publication to the
//! reviewed directory entry. A concurrent link change cannot redirect it.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use kage_core::fsutil::{atomic_write_private_entry, resolve_symlinks, set_new_file_private};
use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, OFlag, OpenHow, ResolveFlag, openat2};

use super::{AuthStore, STALE, STORAGE};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

pub(super) struct Destination<'a> {
    path: &'a Path,
    parent: File,
    name: OsString,
}

impl<'a> Destination<'a> {
    pub(super) fn capture(path: &'a Path) -> Result<Self, &'static str> {
        if !path.is_absolute() {
            return Err(STORAGE);
        }
        let how = OpenHow::new()
            .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
            .resolve(ResolveFlag::RESOLVE_NO_MAGICLINKS);
        match openat2(AT_FDCWD, path, how) {
            Ok(pin) => {
                if !File::from(pin).metadata().is_ok_and(|m| m.is_file()) {
                    return Err(STORAGE);
                }
            }
            Err(Errno::ENOENT) => {}
            Err(_) => return Err(STORAGE),
        }
        let target = resolve_symlinks(path).map_err(|_| STORAGE)?;
        let name = target.file_name().ok_or(STORAGE)?.to_owned();
        if target
            .as_os_str()
            .as_encoded_bytes()
            .rsplit(|b| *b == b'/')
            .next()
            != Some(name.as_encoded_bytes())
        {
            return Err(STORAGE);
        }
        let parent = OpenOptions::new()
            .read(true)
            .custom_flags(OFlag::O_DIRECTORY.bits())
            .open(target.parent().ok_or(STORAGE)?)
            .map_err(|_| STORAGE)?;
        Ok(Self { path, parent, name })
    }

    /// Use the same logical lock as the native store. Opening a malformed
    /// or contended lock must fail without creating the store or waiting.
    pub(super) fn lock(&self) -> Result<File, &'static str> {
        self.verify()?;
        let mut name = self.path.file_name().ok_or(STORAGE)?.to_owned();
        name.push(".lock");
        let directory = File::open(self.path.parent().ok_or(STORAGE)?).map_err(|_| STORAGE)?;
        if name == self.name && identity(&directory)? == identity(&self.parent)? {
            return Err(STORAGE);
        }
        let path = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(&name);
        let create = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && m.nlink() == 1 => false,
            Err(e) if e.kind() == ErrorKind::NotFound => true,
            _ => return Err(STORAGE),
        };
        let lock = OpenOptions::new()
            .write(true)
            .create_new(create)
            .mode(0o600)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_NOCTTY).bits())
            .open(path)
            .map_err(|_| STORAGE)?;
        if create {
            set_new_file_private(&lock).map_err(|_| STORAGE)?;
        }
        let meta = lock.metadata().map_err(|_| STORAGE)?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(STORAGE);
        }
        lock.try_lock().map_err(|_| STORAGE)?;
        let current =
            std::fs::symlink_metadata(self.path.with_file_name(name)).map_err(|_| STORAGE)?;
        if (current.dev(), current.ino()) != (meta.dev(), meta.ino()) {
            return Err(STALE);
        }
        Ok(lock)
    }

    fn entry(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.parent.as_raw_fd())).join(&self.name)
    }

    fn verify(&self) -> Result<(), &'static str> {
        let current = Self::capture(self.path)?;
        if current.name != self.name || identity(&current.parent)? != identity(&self.parent)? {
            return Err(STALE);
        }
        Ok(())
    }

    pub(super) fn read(&self) -> Result<AuthStore, &'static str> {
        self.verify()?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_NOCTTY).bits())
            .open(self.entry());
        match file {
            Ok(file) if file.metadata().is_ok_and(|m| m.is_file()) => decode(file),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(AuthStore::empty()),
            _ => Err(STORAGE),
        }
    }

    pub(super) fn publish(&self, store: &AuthStore) -> Result<(), &'static str> {
        let bytes = store.encoded().map_err(|_| STORAGE)?;
        self.verify()?;
        atomic_write_private_entry(&self.entry(), &bytes).map_err(|_| STORAGE)
    }
}

fn identity(file: &File) -> Result<(u64, u64), &'static str> {
    file.metadata()
        .map(|m| (m.dev(), m.ino()))
        .map_err(|_| STORAGE)
}

/// Reject unknown formats and fields that a typed rewrite would lose.
/// Legacy bare strings are upgraded by the normal credential encoder.
fn decode(file: File) -> Result<AuthStore, &'static str> {
    let StoreValue(value) = serde_json::from_reader(file).map_err(|_| STORAGE)?;
    let object = value.as_object().ok_or(STORAGE)?;
    let store = AuthStore::deserialize(&value).map_err(|_| STORAGE)?;
    if !matches!(store.version, 1 | 2)
        || object
            .keys()
            .any(|k| !matches!(k.as_str(), "version" | "providers"))
    {
        return Err(STORAGE);
    }
    if let Some(providers) = object.get("providers") {
        for credential in providers.as_object().ok_or(STORAGE)?.values() {
            if credential.is_string() {
                continue;
            }
            let entry = credential.as_object().ok_or(STORAGE)?;
            let oauth = credential["type"] == "oauth";
            for key in entry.keys() {
                let known = if oauth {
                    matches!(
                        key.as_str(),
                        "type"
                            | "access_token"
                            | "refresh_token"
                            | "expires_at"
                            | "scope"
                            | "account_id"
                    )
                } else {
                    matches!(key.as_str(), "type" | "key")
                };
                if !known {
                    return Err(STORAGE);
                }
            }
        }
    }
    Ok(store)
}

/// Read only the JSON shapes used by the store. Materializing an ordinary
/// Value first would silently keep only the final occurrence of a field.
struct StoreValue(Value);

impl<'de> Deserialize<'de> for StoreValue {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Unique;
        impl<'de> serde::de::Visitor<'de> for Unique {
            type Value = StoreValue;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a credential store value")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<StoreValue, M::Error> {
                let mut fields = serde_json::Map::new();
                while let Some((name, StoreValue(value))) =
                    map.next_entry::<String, StoreValue>()?
                {
                    if fields.insert(name, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate store field"));
                    }
                }
                Ok(StoreValue(Value::Object(fields)))
            }

            fn visit_str<E>(self, s: &str) -> Result<StoreValue, E> {
                Ok(StoreValue(Value::from(s)))
            }

            fn visit_u64<E>(self, n: u64) -> Result<StoreValue, E> {
                Ok(StoreValue(Value::from(n)))
            }

            fn visit_unit<E>(self) -> Result<StoreValue, E> {
                Ok(StoreValue(Value::Null))
            }
        }
        de.deserialize_any(Unique)
    }
}
