//! Append-only JSONL session storage with branching.
//!
//! Layering: depends only on `kage-core`.
//!
//! Sessions are stored as line-delimited JSON: a single
//! [`entry::Header`] on the first line, followed by any number
//! of [`SessionEntry`] lines appended in order. An undo or rewind
//! appends a [`SessionEntry::Branch`] marker instead of rewriting: the
//! conversation continues from the entry the marker names, and the
//! entries it abandons stay in the file (see [`tree::SessionTree`]).
//! The format is intentionally
//! plain text so it can be inspected with `cat`, searched with `rg`, and
//! transported by ordinary file copy.

pub mod blobs;
pub mod catalog;
pub mod cost;
pub mod entry;
pub mod error;
pub mod external_replay;
pub mod fork;
pub mod layout;
pub mod list;
pub mod migrate;
pub mod outline;
pub mod package;
pub mod reader;
pub mod resume;
pub mod search;
pub mod tree;
pub mod writer;

/// The most bytes one session line may hold, its terminating newline
/// included.
///
/// A line holds one JSON entry. Media of [`blobs::INLINE_MAX`] bytes or
/// more is stored beside the session, so a real entry stays far below
/// this, and the writer cuts the longest strings of one that would not.
/// A longer line is corrupt or hostile, and a reader returns
/// [`SessionError::EntryTooLarge`] rather than buffering it.
pub const MAX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;

pub use blobs::BlobStore;
pub use catalog::CATALOG_FILE;
pub use cost::UsageCost;
pub use entry::{
    BranchEntry, Compaction, Custom, EntryId, ExternalAcpSession, FORMAT_VERSION, Header, Label,
    MessageEntry, ModelChange, RejectedUsage, SessionBackend, SessionEntry, SessionId,
    SessionTitle, ThinkingLevelChange,
};
pub use error::SessionError;
pub use fork::{Snapshot, fork, fork_as, resolve_entry_prefix, snapshot};
pub use list::{SessionCache, SessionSummary, is_agent_session, list};
pub use outline::{Outline, RecordedTimeline, agent_messages};
pub use reader::SessionReader;
pub use resume::{
    ModelAccounting, ReplayAccounting, ReplayResult, ReplayTimes, ReplayUsage, find_by_prefix,
    find_last, replay, replay_tree,
};
pub use search::{DEFAULT_SEARCH_LIMIT, SearchHit, SearchResults, search, search_page};
pub use tree::{SessionTree, TreeNode, TreeWalk};
pub use writer::{SessionWriter, delete_locked, delete_with_agents, is_locked, move_locked};
