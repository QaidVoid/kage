//! Streaming session reader.
//!
//! [`SessionReader::iter`] opens a session file and yields one
//! [`SessionEntry`] per line that is not empty or whitespace-only.
//! Non-final corrupt lines are reported and iteration continues. An
//! unterminated final fragment is forgiven only if it is incomplete.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};

use std::sync::Arc;

use crate::blobs::BlobStore;
use crate::entry::{MessageEntry, SessionEntry};
use crate::error::SessionError;
use crate::outline::Skim;
use kage_core::MessageId;

/// Bytes read from a session file at a time.
const READ_BYTES: usize = 64 * 1024;

/// Streaming reader over a session file.
#[derive(Debug)]
pub struct SessionReader {
    path: PathBuf,
    inner: BufReader<File>,
    done: bool,
    line_no: usize,
    offset: u64,
    torn_trailing: bool,
    /// The line read last, kept for its memory.
    line: Vec<u8>,
    /// Set while only the outline of the file is read.
    skim: Option<Skim>,
}

impl SessionReader {
    /// Open a session file and prepare to stream entries.
    pub fn iter(path: impl Into<PathBuf>) -> Result<Self, SessionError> {
        let path = path.into();
        let file = File::open(&path).map_err(|err| SessionError::Io {
            path: path.clone(),
            source: err,
        })?;
        Self::from_file(path, file)
    }

    /// Prepare to stream entries from an already open file.
    pub(crate) fn from_file(path: PathBuf, mut file: File) -> Result<Self, SessionError> {
        file.rewind().map_err(|source| SessionError::Io {
            path: path.clone(),
            source,
        })?;
        let inner = BufReader::with_capacity(READ_BYTES, file);
        Ok(Self {
            path,
            inner,
            done: false,
            line_no: 0,
            offset: 0,
            torn_trailing: false,
            line: Vec::new(),
            skim: None,
        })
    }

    /// [`Self::from_file`], except that messages of the model and of tools
    /// come without their text. [`Self::into_skimmed`] says where they are.
    pub(crate) fn skimming(path: PathBuf, file: File) -> Result<Self, SessionError> {
        Ok(Self {
            skim: Some(Skim::default()),
            ..Self::from_file(path, file)?
        })
    }

    /// How many bytes of the file were read.
    pub(crate) fn offset(&self) -> u64 {
        self.offset
    }

    /// The file, and where the line of each message that came without its
    /// text starts.
    pub(crate) fn into_skimmed(self) -> (BufReader<File>, HashMap<MessageId, u64>) {
        (self.inner, self.skim.unwrap_or_default().starts)
    }

    /// True if iteration ended on an incomplete unterminated fragment.
    #[must_use]
    pub fn torn_trailing(&self) -> bool {
        self.torn_trailing
    }

    /// Path of the file being read.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `entry` with the media its message keeps in the blob store put
    /// back inline.
    fn hydrated(&self, entry: SessionEntry) -> SessionEntry {
        hydrate(&self.path, entry)
    }
}

/// The entry on one line that starts at `offset`, or `None` for a blank line
/// or a torn final fragment.
pub(crate) fn decode_line(
    path: &Path,
    offset: u64,
    bytes: &[u8],
    terminated: bool,
) -> Result<Option<SessionEntry>, SessionError> {
    match classify_line(bytes, terminated) {
        Line::Entry(entry) => Ok(Some(hydrate(path, entry))),
        Line::Blank | Line::Torn => Ok(None),
        Line::Decode(source) => Err(SessionError::DecodeAt {
            path: path.to_owned(),
            offset,
            source,
        }),
        Line::InvalidUtf8(source) => Err(SessionError::Io {
            path: path.to_owned(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, source),
        }),
    }
}

/// `entry` with the media its message keeps in the blob store beside
/// `path` put back inline.
fn hydrate(path: &Path, entry: SessionEntry) -> SessionEntry {
    let SessionEntry::Message(message) = &entry else {
        return entry;
    };
    match BlobStore::beside(path).hydrate(&message.message) {
        Some(restored) => SessionEntry::Message(MessageEntry {
            message: Arc::new(restored),
            ..message.clone()
        }),
        None => entry,
    }
}

impl Iterator for SessionReader {
    type Item = Result<SessionEntry, SessionError>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            let start = self.offset;
            let mut bytes = std::mem::take(&mut self.line);
            bytes.clear();
            let read = {
                let mut limited = (&mut self.inner).take(crate::MAX_ENTRY_BYTES.saturating_add(1));
                limited.read_until(b'\n', &mut bytes)
            };
            match read {
                Ok(0) => {
                    self.done = true;
                    return None;
                }
                Ok(_) => {}
                Err(source) => {
                    self.done = true;
                    return Some(Err(SessionError::Io {
                        path: self.path.clone(),
                        source,
                    }));
                }
            }
            self.line_no += 1;
            self.offset = self
                .offset
                .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > crate::MAX_ENTRY_BYTES {
                self.done = true;
                return Some(Err(SessionError::EntryTooLarge {
                    path: self.path.clone(),
                    offset: start,
                    size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                    limit: crate::MAX_ENTRY_BYTES,
                }));
            }
            if let Some(entry) = self.skim.as_mut().and_then(|skim| skim.read(&bytes, start)) {
                self.line = bytes;
                return Some(Ok(entry));
            }
            let terminated = bytes.last() == Some(&b'\n');
            let line = classify_line(&bytes, terminated);
            self.line = bytes;
            match line {
                Line::Blank => {}
                Line::Entry(entry) => return Some(Ok(self.hydrated(entry))),
                Line::Torn => {
                    self.done = true;
                    self.torn_trailing = true;
                    return None;
                }
                Line::Decode(source) => {
                    return Some(Err(SessionError::Decode {
                        path: self.path.clone(),
                        line: self.line_no,
                        source,
                    }));
                }
                Line::InvalidUtf8(source) => {
                    return Some(Err(SessionError::Io {
                        path: self.path.clone(),
                        source: std::io::Error::new(std::io::ErrorKind::InvalidData, source),
                    }));
                }
            }
        }
        None
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "avoid an allocation for every session entry"
)]
pub(crate) enum Line {
    Blank,
    Entry(SessionEntry),
    Torn,
    Decode(serde_json::Error),
    InvalidUtf8(std::str::Utf8Error),
}

pub(crate) fn classify_line(bytes: &[u8], terminated: bool) -> Line {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => {
            if !terminated && err.error_len().is_none() {
                let mut prefix = String::from_utf8(bytes[..err.valid_up_to()].to_vec())
                    .expect("valid UTF-8 prefix");
                prefix.push('x');
                if matches!(serde_json::from_str::<serde_json::Value>(&prefix), Err(ref e) if e.is_eof())
                {
                    return Line::Torn;
                }
            }
            return Line::InvalidUtf8(err);
        }
    };
    if text.trim_ascii().is_empty() {
        return Line::Blank;
    }
    match serde_json::from_str::<SessionEntry>(text) {
        Ok(entry) => Line::Entry(entry),
        Err(_err)
            if !terminated
                && matches!(serde_json::from_str::<serde_json::Value>(text), Err(ref e) if e.is_eof()) =>
        {
            Line::Torn
        }
        Err(err) => Line::Decode(err),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use chrono::Utc;
    use kage_core::{Content, Message, Role};
    use tempfile::tempdir;

    use super::*;
    use crate::MAX_ENTRY_BYTES;
    use crate::entry::{
        EntryId, FORMAT_VERSION, Header, Label, MessageEntry, SessionEntry, SessionId,
    };
    use crate::writer::SessionWriter;

    fn fresh_header() -> Header {
        Header {
            version: FORMAT_VERSION,
            session: SessionId::new(),
            id: EntryId::new(),
            ts: Utc::now(),
            cwd: PathBuf::from("/tmp"),
            model: "anthropic:claude".into(),
            system_prompt: "sys".into(),
            parent_session: None,
            parent_entry: None,
            backend: None,
        }
    }

    fn label(text: &str) -> SessionEntry {
        SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: text.into(),
            anchor: EntryId::new(),
        })
    }

    #[test]
    fn round_trips_writer_to_reader() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&label("a")).unwrap();
        w.append(&SessionEntry::Message(MessageEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            message: Arc::new(Message::new(
                Role::User,
                vec![Content::Text { text: "hi".into() }],
                None,
            )),
            usage: None,
        }))
        .unwrap();
        w.append(&label("b")).unwrap();
        drop(w);

        let reader = SessionReader::iter(&path).unwrap();
        let entries: Vec<_> = reader.collect::<Result<_, _>>().unwrap();
        assert_eq!(entries.len(), 4);
        assert!(matches!(entries[0], SessionEntry::Header(_)));
        assert!(matches!(entries[1], SessionEntry::Label(_)));
        assert!(matches!(entries[2], SessionEntry::Message(_)));
        assert!(matches!(entries[3], SessionEntry::Label(_)));
    }

    #[test]
    fn torn_trailing_line_is_silently_dropped() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&label("kept")).unwrap();
        drop(w);
        // Simulate a crashed appender: append half a line with no terminator.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let mut raw = std::fs::read(&path).unwrap();
        raw.extend_from_slice(b"{\"type\":\"label\",\"id\":\"01");
        std::fs::write(&path, raw).unwrap();

        let mut reader = SessionReader::iter(&path).unwrap();
        let mut count = 0;
        for item in reader.by_ref() {
            item.expect("interior entries must parse");
            count += 1;
        }
        assert_eq!(count, 2);
        assert!(reader.torn_trailing());
    }

    #[test]
    fn terminated_corrupt_trailing_line_is_a_decode_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&label("kept")).unwrap();
        drop(w);
        // A corrupt line that does end with `\n` is not a torn write.
        let mut raw = std::fs::read(&path).unwrap();
        raw.extend_from_slice(b"{\"corrupt\": true}\n");
        std::fs::write(&path, raw).unwrap();

        let mut reader = SessionReader::iter(&path).unwrap();
        assert!(matches!(reader.next(), Some(Ok(SessionEntry::Header(_)))));
        assert!(matches!(reader.next(), Some(Ok(SessionEntry::Label(_)))));
        let err = reader.next().unwrap().unwrap_err();
        assert!(
            matches!(err, SessionError::Decode { line: 3, .. }),
            "{err:?}"
        );
        assert!(reader.next().is_none());
        assert!(!reader.torn_trailing());
    }

    #[test]
    fn interior_decode_failure_is_an_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        // Header line, then an obviously bogus interior line, then a valid line.
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let valid = serde_json::to_string(&label("ok")).unwrap();
        let bogus = "{\"type\":\"label\",\"id\":\"oops\"}";
        let raw = format!("{header}\n{bogus}\n{valid}\n");
        std::fs::write(&path, raw).unwrap();

        let mut reader = SessionReader::iter(&path).unwrap();
        assert!(matches!(reader.next(), Some(Ok(SessionEntry::Header(_)))));
        let err = reader.next().unwrap().unwrap_err();
        assert!(matches!(err, SessionError::Decode { line: 2, .. }));
        assert!(matches!(reader.next(), Some(Ok(SessionEntry::Label(_)))));
        assert!(reader.next().is_none());
        assert!(!reader.torn_trailing());
    }

    #[test]
    fn empty_interior_line_is_skipped() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let valid = serde_json::to_string(&label("ok")).unwrap();
        let raw = format!("{header}\n\n{valid}\n");
        std::fs::write(&path, raw).unwrap();

        let reader = SessionReader::iter(&path).unwrap();
        let entries: Vec<_> = reader.collect::<Result<_, _>>().unwrap();
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn whitespace_only_line_is_skipped() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let valid = serde_json::to_string(&label("ok")).unwrap();
        let raw = format!("{header}\n   \n{valid}\n");
        std::fs::write(&path, raw).unwrap();

        let reader = SessionReader::iter(&path).unwrap();
        let entries: Vec<_> = reader.collect::<Result<_, _>>().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(matches!(entries[0], SessionEntry::Header(_)));
        assert!(matches!(entries[1], SessionEntry::Label(_)));
    }

    #[test]
    fn entry_past_the_cap_is_an_error_and_ends_the_scan() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let mut raw = format!("{header}\n").into_bytes();
        let header_len = u64::try_from(raw.len()).unwrap();
        raw.extend(std::iter::repeat_n(
            b'x',
            usize::try_from(MAX_ENTRY_BYTES).unwrap() + 1,
        ));
        raw.push(b'\n');
        raw.extend_from_slice(b"{}\n");
        std::fs::write(&path, raw).unwrap();

        let mut reader = SessionReader::iter(&path).unwrap();
        assert!(matches!(reader.next(), Some(Ok(SessionEntry::Header(_)))));
        let err = reader.next().unwrap().unwrap_err();
        assert!(
            matches!(
                err,
                SessionError::EntryTooLarge {
                    offset,
                    size,
                    limit,
                    ..
                } if offset == header_len
                    && size == MAX_ENTRY_BYTES + 1
                    && limit == MAX_ENTRY_BYTES
            ),
            "{err:?}"
        );
        assert!(reader.next().is_none());
        assert!(!reader.torn_trailing());
    }

    #[test]
    fn entry_at_the_cap_is_accepted() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let header = serde_json::to_string(&SessionEntry::Header(fresh_header())).unwrap();
        let mut raw = format!("{header}\n").into_bytes();
        let label = serde_json::to_string(&label("ok")).unwrap();
        raw.extend_from_slice(label.as_bytes());
        let filler = usize::try_from(MAX_ENTRY_BYTES).unwrap() - raw.len() - 1;
        raw.extend(std::iter::repeat_n(b' ', filler));
        raw.push(b'\n');
        std::fs::write(&path, raw).unwrap();

        let mut reader = SessionReader::iter(&path).unwrap();
        assert!(matches!(reader.next(), Some(Ok(SessionEntry::Header(_)))));
        assert!(matches!(reader.next(), Some(Ok(SessionEntry::Label(_)))));
        assert!(reader.next().is_none());
    }

    #[test]
    fn open_missing_file_errors() {
        let err = SessionReader::iter("/nonexistent/path/here.jsonl").unwrap_err();
        assert!(matches!(err, SessionError::Io { .. }));
    }
}
