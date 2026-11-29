//! Error type returned by session reader and writer.

use std::path::PathBuf;

use crate::entry::EntryId;

/// Anything that can go wrong reading or writing a session file.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// I/O failure on a session file. The path is included for context.
    #[error("session io failed at {path}: {source}")]
    Io {
        /// Path of the offending file.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// JSON encoding failed while serializing an entry.
    #[error("session encode failed at {path}: {source}")]
    Encode {
        /// Path the entry was destined for.
        path: PathBuf,
        /// Underlying `serde_json` error.
        #[source]
        source: serde_json::Error,
    },
    /// JSON decoding failed for a line.
    ///
    /// An unterminated trailing line is instead treated as a torn
    /// write and forgiven, so this error names a line the file really
    /// holds complete.
    #[error("session decode failed at {path} line {line}: {source}")]
    Decode {
        /// Path of the file being read.
        path: PathBuf,
        /// 1-based line number of the offending line.
        line: usize,
        /// Underlying `serde_json` error.
        #[source]
        source: serde_json::Error,
    },
    /// JSON decoding failed for a line found while reading backwards,
    /// where the 1-based line number is not known. The offset is the
    /// byte where the line begins.
    #[error("session decode failed at {path} offset {offset}: {source}")]
    DecodeAt {
        /// Path of the file being read.
        path: PathBuf,
        /// Byte offset of the start of the offending line.
        offset: u64,
        /// Underlying `serde_json` error.
        #[source]
        source: serde_json::Error,
    },
    /// A line exceeded the most bytes one session line may hold. The
    /// offset is the byte where the line begins.
    #[error("session {path}: the line at offset {offset} is {size} bytes; the limit is {limit}")]
    EntryTooLarge {
        /// Path of the file being read.
        path: PathBuf,
        /// Byte offset of the start of the oversized line.
        offset: u64,
        /// Bytes read from the line before giving up.
        size: u64,
        /// The most bytes one line may hold.
        limit: u64,
    },
    /// Session file was written with a schema version this build cannot
    /// interpret. Refusing up front beats opaque decode errors partway
    /// through replaying a newer format.
    #[error("session {path} uses format version {found}; this build supports version {supported}")]
    UnsupportedVersion {
        /// Path of the offending file.
        path: PathBuf,
        /// Version recorded in the file's header.
        found: u32,
        /// Highest version this build understands.
        supported: u32,
    },
    /// The session catalog was written by a newer build whose schema
    /// this one does not know. Rebuilding it would discard the newer
    /// build's data, so it is refused instead.
    #[error("catalog {path} uses schema version {found}; this build supports up to {supported}")]
    CatalogVersion {
        /// Path of the catalog database.
        path: PathBuf,
        /// Schema version recorded in the catalog.
        found: i32,
        /// Highest schema version this build understands.
        supported: i32,
    },
    /// Another process holds the advisory lock on this session file.
    /// Appending from two processes would interleave two JSONL streams
    /// into one file.
    #[error("session {path} is locked by another kage process")]
    Locked {
        /// Path of the locked file.
        path: PathBuf,
    },
    /// A write or flush failed after bytes may have reached the file, so
    /// the writer refuses further appends until the file is reopened.
    #[error("session {path} cannot be appended after a failed write; reopen it first")]
    Poisoned {
        /// Path of the file the writer could no longer append to.
        path: PathBuf,
    },
    /// Session file exists but holds no entries at all.
    #[error("session {path} is empty")]
    Empty {
        /// Path of the offending file.
        path: PathBuf,
    },
    /// First entry of the session file is not a header, so the file
    /// can neither be replayed nor forked from.
    #[error("session {path}: first entry is not a header")]
    MissingHeader {
        /// Path of the offending file.
        path: PathBuf,
    },
    /// The file holds a single line that never received its `\n`, so
    /// the session header never landed completely. There is no
    /// complete line to keep and appending would glue the next entry
    /// onto the fragment, so `open` refuses instead of repairing.
    #[error("session {path}: header line never completed, nothing to repair into")]
    TornHeader {
        /// Path of the offending file.
        path: PathBuf,
    },
    /// A header appeared again after the first entry. A session file
    /// carries exactly one header, at the top.
    #[error("session {path}: second header in file")]
    SecondHeader {
        /// Path of the offending file.
        path: PathBuf,
    },
    /// Generic forks cannot create or copy an external session identity.
    #[error("generic fork cannot use an external session identity at {path}")]
    ExternalFork {
        /// Source or destination whose identity is external.
        path: PathBuf,
    },
    /// A fork failed and its partial destination could not be removed,
    /// so a session that looks complete may remain on disk.
    #[error("session {path}: {original}; removing the partial copy failed: {cleanup}")]
    ForkCleanup {
        /// Destination the fork tried to create.
        path: PathBuf,
        /// Why the fork failed.
        #[source]
        original: Box<SessionError>,
        /// Why the partial destination could not be removed.
        cleanup: Box<SessionError>,
    },
    /// A fork or rewind named an entry id the source session does not
    /// have.
    #[error("session {path} has no entry {at}")]
    EntryNotFound {
        /// Path of the source file.
        path: PathBuf,
        /// The requested entry id.
        at: EntryId,
    },
    /// A [`crate::BranchEntry`] marker names an entry that does not
    /// exist at or before it, so the file's branch tree cannot be
    /// walked.
    #[error("session {path}: branch marker names entry {at}, which the file does not hold")]
    BranchTarget {
        /// Path of the offending file.
        path: PathBuf,
        /// The branch target no earlier entry has.
        at: EntryId,
    },
    /// A search query could not be parsed into terms and phrases.
    #[error("invalid search query {query:?}: {reason}")]
    InvalidQuery {
        /// The query as the caller supplied it.
        query: String,
        /// What is wrong with the query.
        reason: &'static str,
    },
}
