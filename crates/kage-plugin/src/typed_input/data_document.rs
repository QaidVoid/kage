//! Bounded, versioned Stav documents written by the native host.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use stav::{
    Checked, Diagnostic, Diagnostics, Edition, Host, ImportRoot, Limits, MemoryLoader, RootSpec,
    Source, Span, Value,
};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use super::syntax;

/// Provisional encoded size limit for all machine-written document classes.
/// No measured size meets the read budget in the ignored `kage-cli` test `document_read_budget`.
pub const READER_LIMIT: usize = 256 * 1024;

/// The schema and storage policy of one kind of machine-written document.
#[derive(Clone, Copy)]
pub struct Class {
    /// Stable name used to identify the class in compiler diagnostics.
    pub name: &'static str,
    /// Trusted Stav type declarations for this schema version.
    pub schema: &'static str,
    /// Name of the root struct for this version.
    pub root: &'static str,
    /// Supported value of the required integer field named schema.
    pub version: i64,
    /// Maximum encoded length in bytes. Document classes use [`READER_LIMIT`].
    pub limit: usize,
    /// Whether a successful refresh may replace corrupt data.
    pub rebuildable: bool,
}

/// A document refusal. Display and debug output omit source paths and values.
#[derive(thiserror::Error)]
pub enum Error {
    /// The schema or language edition requires a newer reader.
    #[error("The document requires a newer reader.")]
    Newer,
    /// Syntax, evaluation, or encoding failed. Diagnostics may contain private input.
    #[error("The document is invalid.")]
    Invalid(Diagnostics),
    /// The existing or rendered document exceeds its byte limit.
    #[error("The document exceeds its size limit.")]
    Size,
    /// Opening, locking, reading or replacing the document failed.
    #[error("Could not access the document.")]
    Storage,
}

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl Error {
    pub(super) fn problem_at(text: &str, code: &'static str, offset: usize) -> Self {
        Self::Invalid(Diagnostics::single(
            "document".into(),
            text,
            Diagnostic::error(
                code,
                Span {
                    start: offset,
                    end: offset,
                },
                "Invalid data document.",
            ),
        ))
    }
}

impl Class {
    /// Define a document class with the shared reader limit.
    #[must_use]
    pub const fn new(
        name: &'static str,
        schema: &'static str,
        root: &'static str,
        version: i64,
        rebuildable: bool,
    ) -> Self {
        Self {
            name,
            schema,
            root,
            version,
            limit: READER_LIMIT,
            rebuildable,
        }
    }

    fn check(&self, directory: &Path, text: &str) -> Result<Checked, Error> {
        let entry = directory.join("input.stav");
        let loader = MemoryLoader::new().with_file(&entry, text);
        let mut host = Host::new(loader);
        host.prelude.push(Source::new(self.name, self.schema));
        let mut spec = RootSpec::new(self.root, vec![entry], vec![ImportRoot::new(directory)]);
        spec.editions = Edition::FIRST..=Edition::FIRST;
        spec.unique_attributes = true;
        stav::check(&host, &spec).map_err(Error::Invalid)
    }

    fn decode(&self, directory: &Path, text: &str) -> Result<Value, Error> {
        let variants = syntax::version(text, self.version, Some(self))?;
        let checked = self.check(directory, text)?;
        syntax::check_variant_uses(&checked, &directory.join("input.stav"), text, variants)?;
        checked
            .eval(&Limits::default())
            .map(|e| e.value().clone())
            .map_err(Error::Invalid)
    }

    fn existing(&self, path: &Path) -> Result<Option<Value>, Error> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Error::Storage),
        };
        self.read_file(file, path).map(Some)
    }

    fn read_file(&self, file: File, path: &Path) -> Result<Value, Error> {
        let limit = self.limit as u64;
        if file.metadata().map_err(|_| Error::Storage)?.len() > limit {
            return Err(Error::Size);
        }
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Storage)?;
        if bytes.len() > self.limit {
            return Err(Error::Size);
        }
        let text =
            std::str::from_utf8(&bytes).map_err(|_| Error::problem_at("", "invalid-utf8", 0))?;
        self.decode(parent(path)?, text)
    }

    /// Read and check the existing document without modifying its directory.
    ///
    /// # Errors
    ///
    /// Refuses missing, unreadable, oversized, invalid or newer documents.
    pub fn read(&self, path: &Path) -> Result<Value, Error> {
        self.existing(path)?.ok_or(Error::Storage)
    }

    /// Verify and render a complete Stav root value, then replace the document
    /// under its sibling lock.
    ///
    /// # Errors
    ///
    /// Refuses incompatible values, oversized or newer documents, invalid preserved
    /// documents, and filesystem failures before replacement.
    pub fn write(&self, path: &Path, value: &Value) -> Result<(), Error> {
        let directory = parent(path)?;
        let checked = self.check(directory, "")?;
        let text = checked
            .render_stav(path, value, &Limits::default(), Edition::FIRST)
            .map_err(Error::Invalid)?;
        if text.len() > self.limit {
            return Err(Error::Size);
        }
        self.decode(directory, &text)?;
        let lock = open_lock(path)?;
        lock.lock().map_err(|_| Error::Storage)?;
        match self.existing(path) {
            Ok(_) => {}
            Err(Error::Invalid(_)) if self.rebuildable => {}
            Err(e) => return Err(e),
        }
        replace(path, text.as_bytes())
    }
}

fn parent(path: &Path) -> Result<&Path, Error> {
    let parent = path.parent().ok_or(Error::Storage)?;
    Ok(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
}

fn sibling(path: &Path, suffix: &str) -> Result<PathBuf, Error> {
    let mut name = path.file_name().ok_or(Error::Storage)?.to_os_string();
    name.push(suffix);
    Ok(path.with_file_name(name))
}

/// Open the stable sibling lock that serializes writers of `path`.
///
/// A document that is a symbolic link is refused before the lock exists, so
/// creating the lock can never create the document through that link. On
/// Unix the opened lock must also be a distinct, single-link regular file.
/// Other platforms only check that the lock is a regular file. A hard link
/// that the same user plants is file replacement by that user, which is
/// outside the threat model.
fn open_lock(path: &Path) -> Result<File, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(Error::Storage),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(Error::Storage),
        _ => {}
    }
    let name = sibling(path, ".lock")?;
    let lock = match File::create_new(&name) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(&name)
                .map_err(|_| Error::Storage)?
                .is_file()
            {
                return Err(Error::Storage);
            }
            let mut options = OpenOptions::new();
            #[cfg(unix)]
            options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
            options
                .read(true)
                .write(true)
                .open(&name)
                .map_err(|_| Error::Storage)?
        }
        Err(_) => return Err(Error::Storage),
    };
    #[cfg(unix)]
    {
        let opened = lock.metadata().map_err(|_| Error::Storage)?;
        if !opened.is_file() || opened.nlink() != 1 {
            return Err(Error::Storage);
        }
        match fs::metadata(path) {
            Ok(doc) if (opened.dev(), opened.ino()) == (doc.dev(), doc.ino()) => {
                return Err(Error::Storage);
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(Error::Storage),
            _ => {}
        }
    }
    Ok(lock)
}

fn replace(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (temp, mut file) = loop {
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = sibling(path, &format!(".{}.{}.tmp", std::process::id(), nonce))?;
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        options.mode(0o600);
        match options.write(true).create_new(true).open(&temp) {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(Error::Storage),
        }
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if written.and_then(|()| fs::rename(&temp, path)).is_err() {
        fs::remove_file(temp).map_err(|_| Error::Storage)?;
        return Err(Error::Storage);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
