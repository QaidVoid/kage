//! Streaming session reader.
//!
//! [`SessionReader::iter`] opens a session file and yields one
//! [`SessionEntry`] per line that is not empty or whitespace-only.
//! Non-final corrupt lines are reported and iteration continues. An
//! unterminated final fragment is forgiven only if it is incomplete.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use std::sync::Arc;

use crate::blobs::BlobStore;
use crate::entry::{MessageEntry, SessionEntry};
use crate::error::SessionError;

/// One page of entries read backwards from the end of a session file.
#[derive(Debug)]
pub struct HistoryPage {
    /// The page's entries, oldest first.
    pub entries: Vec<SessionEntry>,
    /// The byte offset of the page's oldest entry, to pass as `before`
    /// for the next older page. `None` when the page reached the start
    /// of the file.
    pub cursor: Option<u64>,
}

impl HistoryPage {
    fn empty() -> Self {
        Self {
            entries: Vec::new(),
            cursor: None,
        }
    }
}

/// Bytes read per backward seek while paging history.
const HISTORY_CHUNK: u64 = 64 * 1024;

/// Streaming reader over a session file.
#[derive(Debug)]
pub struct SessionReader {
    path: PathBuf,
    inner: BufReader<File>,
    done: bool,
    line_no: usize,
    offset: u64,
    torn_trailing: bool,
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
        let inner = BufReader::new(file);
        Ok(Self {
            path,
            inner,
            done: false,
            line_no: 0,
            offset: 0,
            torn_trailing: false,
        })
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

    /// Reads at most `limit` entries ending at byte offset `before`,
    /// exclusive, or at the end of the file when `before` is `None`.
    /// Only the bytes the page needs are read: the scan seeks back from
    /// the end in chunks and stops once the page is full or the file's
    /// start is reached. Pass the returned cursor as `before` to read
    /// the next older page. A zero `limit` returns an empty page with no
    /// cursor.
    pub fn history(
        path: impl Into<PathBuf>,
        before: Option<u64>,
        limit: usize,
    ) -> Result<HistoryPage, SessionError> {
        let path = path.into();
        if limit == 0 {
            return Ok(HistoryPage::empty());
        }
        let mut file = File::open(&path).map_err(|source| SessionError::Io {
            path: path.clone(),
            source,
        })?;
        let len = file
            .metadata()
            .map_err(|source| SessionError::Io {
                path: path.clone(),
                source,
            })?
            .len();
        let end = before.unwrap_or(len).min(len);
        if end == 0 {
            return Ok(HistoryPage::empty());
        }
        let mut start = end;
        let mut region = Vec::new();
        loop {
            let complete_start = if start == 0 {
                0
            } else {
                match region.iter().position(|&byte| byte == b'\n') {
                    Some(at) => start + u64::try_from(at + 1).unwrap_or(u64::MAX),
                    None => end,
                }
            };
            if complete_start < end {
                let skip = usize::try_from(complete_start - start).unwrap_or(0);
                if let Some(page) = decode_page(&path, &region[skip..], complete_start, limit)? {
                    return Ok(page);
                }
            }
            let take = HISTORY_CHUNK.min(start);
            let next = start - take;
            let mut chunk = vec![0u8; usize::try_from(take).unwrap_or(0)];
            file.seek(SeekFrom::Start(next))
                .and_then(|_| file.read_exact(&mut chunk))
                .map_err(|source| SessionError::Io {
                    path: path.clone(),
                    source,
                })?;
            chunk.extend_from_slice(&region);
            region = chunk;
            start = next;
            check_trailing_line(&path, &region, end, start)?;
        }
    }

    /// `entry` with the media its message keeps in the blob store put
    /// back inline.
    fn hydrated(&self, entry: SessionEntry) -> SessionEntry {
        hydrate(&self.path, entry)
    }
}

/// The newest page in `region`, whose first byte is at `start`, or
/// `None` when fewer than `limit` lines are complete and older bytes
/// remain to be read.
fn decode_page(
    path: &Path,
    region: &[u8],
    start: u64,
    limit: usize,
) -> Result<Option<HistoryPage>, SessionError> {
    let non_blank: Vec<(u64, &[u8], bool)> = complete_lines(region, start)
        .into_iter()
        .filter(|(_, bytes, _)| !bytes.trim_ascii().is_empty())
        .collect();
    if non_blank.len() < limit && start > 0 {
        return Ok(None);
    }
    let take_from = non_blank.len().saturating_sub(limit);
    let cursor = if non_blank.len() > limit || start > 0 {
        non_blank.get(take_from).map(|(offset, ..)| *offset)
    } else {
        None
    };
    let mut entries = Vec::with_capacity(non_blank.len() - take_from);
    for (offset, bytes, terminated) in &non_blank[take_from..] {
        if let Some(entry) = decode_line(path, *offset, bytes, *terminated)? {
            entries.push(entry);
        }
    }
    Ok(Some(HistoryPage { entries, cursor }))
}

/// One line of a page, or `None` for a blank line or a torn final
/// fragment.
fn decode_line(
    path: &Path,
    offset: u64,
    bytes: &[u8],
    terminated: bool,
) -> Result<Option<SessionEntry>, SessionError> {
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if size > crate::MAX_ENTRY_BYTES {
        return Err(SessionError::EntryTooLarge {
            path: path.to_owned(),
            offset,
            size,
            limit: crate::MAX_ENTRY_BYTES,
        });
    }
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

/// Refuse a trailing line that grew past the entry limit while it is
/// being assembled, before the whole file is read.
fn check_trailing_line(
    path: &Path,
    region: &[u8],
    end: u64,
    start: u64,
) -> Result<(), SessionError> {
    if let Some(at) = region.iter().rposition(|&byte| byte == b'\n') {
        let size = u64::try_from(region.len() - at - 1).unwrap_or(u64::MAX);
        if size > crate::MAX_ENTRY_BYTES {
            return Err(SessionError::EntryTooLarge {
                path: path.to_owned(),
                offset: end.saturating_sub(size),
                size,
                limit: crate::MAX_ENTRY_BYTES,
            });
        }
    } else if start == 0 {
        let size = u64::try_from(region.len()).unwrap_or(u64::MAX);
        if size > crate::MAX_ENTRY_BYTES {
            return Err(SessionError::EntryTooLarge {
                path: path.to_owned(),
                offset: 0,
                size,
                limit: crate::MAX_ENTRY_BYTES,
            });
        }
    }
    Ok(())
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

/// The lines of `region`, whose first byte is at `start`, with the
/// byte offset each begins at and whether it ended with a newline.
fn complete_lines(region: &[u8], start: u64) -> Vec<(u64, &[u8], bool)> {
    let mut lines = Vec::new();
    let mut offset = start;
    let mut line_start = 0;
    for (at, &byte) in region.iter().enumerate() {
        if byte == b'\n' {
            lines.push((offset, &region[line_start..at], true));
            offset = offset.saturating_add(u64::try_from(at - line_start + 1).unwrap_or(u64::MAX));
            line_start = at + 1;
        }
    }
    if line_start < region.len() {
        lines.push((offset, &region[line_start..], false));
    }
    lines
}

impl Iterator for SessionReader {
    type Item = Result<SessionEntry, SessionError>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            let start = self.offset;
            let mut bytes = Vec::new();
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
            let terminated = bytes.last() == Some(&b'\n');
            match classify_line(&bytes, terminated) {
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

#[cfg(test)]
mod history_tests {
    use super::*;
    use crate::entry::{EntryId, FORMAT_VERSION, Header, Label, SessionId};
    use chrono::Utc;

    fn header() -> Header {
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

    fn line(text: &str) -> String {
        let entry = SessionEntry::Label(Label {
            id: EntryId::new(),
            ts: Utc::now(),
            text: text.into(),
            anchor: EntryId::new(),
        });
        let mut line = serde_json::to_string(&entry).unwrap();
        line.push('\n');
        line
    }

    fn write_many(dir: &Path, count: usize, corrupt_after_header: bool) -> PathBuf {
        let path = dir.join("sess.jsonl");
        let mut raw = serde_json::to_string(&SessionEntry::Header(header())).unwrap();
        raw.push('\n');
        if corrupt_after_header {
            raw.push_str("{\"type\":\"label\",\"id\":\"oops\"}\n");
        }
        for index in 0..count {
            raw.push_str(&line(&format!("entry-{index}")));
        }
        std::fs::write(&path, raw).unwrap();
        path
    }

    fn text(entry: &SessionEntry) -> Option<&str> {
        match entry {
            SessionEntry::Label(label) => Some(&label.text),
            _ => None,
        }
    }

    #[test]
    fn a_large_session_pages_back_from_the_tail_without_reading_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_many(dir.path(), 100_000, true);

        let first = SessionReader::history(&path, None, 256).unwrap();
        assert_eq!(first.entries.len(), 256);
        assert_eq!(text(&first.entries[0]), Some("entry-99744"));
        assert_eq!(text(&first.entries[255]), Some("entry-99999"));
        assert!(first.cursor.is_some(), "older entries remain");

        let mut cursor = first.cursor;
        for page in 0..5 {
            let older = SessionReader::history(&path, cursor, 256)
                .unwrap_or_else(|err| panic!("page {page} read the corrupt start: {err}"));
            assert_eq!(older.entries.len(), 256);
            let expected = format!("entry-{}", 99_999 - (page + 1) * 256);
            assert_eq!(text(&older.entries[255]), Some(expected.as_str()));
            cursor = older.cursor;
        }
    }

    #[test]
    fn paging_reaches_the_start_with_every_entry_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_many(dir.path(), 1_000, false);

        let mut pages = Vec::new();
        let mut before = None;
        loop {
            let page = SessionReader::history(&path, before, 100).unwrap();
            assert!(page.entries.len() <= 100);
            pages.push(page.entries);
            match page.cursor {
                Some(cursor) => before = Some(cursor),
                None => break,
            }
        }
        assert_eq!(pages.len(), 11);
        let mut entries = Vec::new();
        for page in pages.into_iter().rev() {
            entries.extend(page);
        }
        assert_eq!(entries.len(), 1_001);
        assert!(matches!(entries[0], SessionEntry::Header(_)));
        let labels: Vec<&str> = entries.iter().filter_map(text).collect();
        assert_eq!(labels.len(), 1_000);
        for (index, label) in labels.iter().enumerate() {
            let expected = format!("entry-{index}");
            assert_eq!(*label, expected.as_str());
        }
    }

    #[test]
    fn a_corrupt_line_is_reported_at_its_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_many(dir.path(), 1_000, true);
        let first = SessionReader::history(&path, None, 50).unwrap();
        let mut cursor = first.cursor.expect("the corrupt line is older");
        let error = loop {
            match SessionReader::history(&path, Some(cursor), 50) {
                Ok(page) => cursor = page.cursor.expect("the corrupt line is older"),
                Err(error) => break error,
            }
        };
        match error {
            SessionError::DecodeAt { offset, .. } => assert!(offset > 0),
            other => panic!("expected a decode error, got {other:?}"),
        }
    }
}
