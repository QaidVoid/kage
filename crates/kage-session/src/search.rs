//! Full-text search across recorded sessions.
//!
//! [`search`] and [`search_page`] query an FTS5 index of session entries
//! kept in the sessions catalog. The index is brought up to date from the
//! session files before each query, reading only files whose length or
//! mtime changed. Indexed text is the header system prompt, message text
//! of every role, thinking, tool calls and results, compaction summaries,
//! session titles and agent names. Media bytes stay out.
//!
//! The query grammar is a list of whitespace-separated terms, where a term
//! wrapped in double quotes is an exact phrase. Every term is escaped before
//! it reaches FTS5, so `*` and `NEAR(` are literal text and cannot change
//! the query syntax. A double quote opens or closes a phrase, so one inside
//! a bare term is invalid. A query with an unclosed or empty quoted phrase,
//! or no terms at all, is a [`SessionError::InvalidQuery`].
//!
//! Hits are ordered by title match, then agent match, then BM25 rank, then
//! newest entry, then entry id. The order is stable. A page
//! reports the total number of matches before its limit.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use kage_core::{Content, Message, Role};

use crate::catalog::{Catalog, IndexHit, IndexRow};
use crate::entry::SessionEntry;
use crate::error::SessionError;

/// Hits returned by callers that do not choose their own limit.
pub const DEFAULT_SEARCH_LIMIT: usize = 200;

/// One match returned by [`search`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    /// Path of the session file containing the match.
    pub path: PathBuf,
    /// 1-based line number within the file.
    pub line_no: u64,
    /// Matched line with its trailing newline stripped, decoded as UTF-8
    /// with invalid bytes replaced by U+FFFD.
    pub line: String,
}

impl SearchHit {
    /// Best-effort decode of the matched line as a [`SessionEntry`]. Returns
    /// `None` for lines that aren't valid entries (which `kage` does not
    /// write but `kage search` may encounter in stray files).
    #[must_use]
    pub fn entry(&self) -> Option<SessionEntry> {
        serde_json::from_str(&self.line).ok()
    }
}

/// One page of search results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchResults {
    /// Matching entries in ranked order, at most the requested limit.
    pub hits: Vec<SearchHit>,
    /// Number of matching entries before the limit was applied.
    pub total: usize,
}

/// Run `query` against the sessions in `dir` and return up to `max_hits`
/// hits. The query is a list of terms and quoted phrases, all of which must
/// match.
pub fn search(dir: &Path, query: &str, max_hits: usize) -> Result<Vec<SearchHit>, SessionError> {
    Ok(search_page(dir, query, max_hits)?.hits)
}

/// Run `query` against the sessions in `dir` and return one page of hits
/// plus the total number of matches before the limit. The query is a list
/// of terms and quoted phrases, all of which must match.
pub fn search_page(dir: &Path, query: &str, limit: usize) -> Result<SearchResults, SessionError> {
    let query = parse_query(query)?;
    if !dir.is_dir() {
        return Ok(SearchResults {
            hits: Vec::new(),
            total: 0,
        });
    }
    let summaries = crate::list::list(dir)?;
    let mut catalog = open_catalog(dir)?;
    sync_index(dir, &summaries, &mut catalog)?;
    let (indexed, total) = catalog
        .search_index(&query, limit)
        .map_err(|err| catalog_error(dir, err))?;
    let hits = indexed.iter().filter_map(search_hit).collect();
    Ok(SearchResults { hits, total })
}

fn open_catalog(dir: &Path) -> Result<Catalog, SessionError> {
    if let Some(catalog) = Catalog::open(dir)? {
        return Ok(catalog);
    }
    Catalog::in_memory().map_err(|err| catalog_error(dir, err))
}

fn sync_index(
    dir: &Path,
    summaries: &[crate::list::SessionSummary],
    catalog: &mut Catalog,
) -> Result<(), SessionError> {
    let indexed = catalog
        .indexed_files()
        .map_err(|err| catalog_error(dir, err))?;
    let mut live = HashSet::new();
    for summary in summaries {
        live.insert(summary.path.clone());
        let Ok(meta) = std::fs::metadata(&summary.path) else {
            continue;
        };
        let offset = meta.len();
        let mtime = meta.modified().ok();
        if indexed.get(&summary.path) == Some(&(offset, mtime)) {
            continue;
        }
        let (rows, indexed_offset) = index_file(&summary.path)?;
        catalog
            .replace_index(&summary.path, indexed_offset, mtime, &rows)
            .map_err(|err| catalog_error(dir, err))?;
    }
    let removed: Vec<PathBuf> = indexed
        .keys()
        .filter(|path| !live.contains(*path))
        .cloned()
        .collect();
    if !removed.is_empty() {
        catalog
            .remove_index(&removed)
            .map_err(|err| catalog_error(dir, err))?;
    }
    Ok(())
}

/// The index rows of the session file at `path` and the offset they
/// reach. A line over [`crate::MAX_ENTRY_BYTES`] is skipped unindexed, so
/// the entries after it are still found and the file is not read again
/// on every search.
fn index_file(path: &Path) -> Result<(Vec<IndexRow>, u64), SessionError> {
    let file = File::open(path).map_err(|source| SessionError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut reader = BufReader::with_capacity(128 * 1024, file);
    let mut buf = Vec::new();
    let mut offset = 0u64;
    let mut line_no = 0u64;
    let mut session = None;
    let mut rows = Vec::new();
    loop {
        let n = crate::list::read_line_capped(&mut reader, &mut buf).map_err(|source| {
            SessionError::Io {
                path: path.to_path_buf(),
                source,
            }
        })?;
        if n == 0 && buf.is_empty() {
            break;
        }
        line_no += 1;
        if n == 0 {
            let rest = reader
                .skip_until(b'\n')
                .map_err(|source| SessionError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            offset += (buf.len() + rest) as u64;
            continue;
        }
        let line = buf.trim_ascii_end();
        if !line.is_empty()
            && let Ok(entry) = serde_json::from_slice::<SessionEntry>(line)
        {
            if let SessionEntry::Header(header) = &entry {
                session = Some(header.session.to_string());
            }
            if let Some(row) = index_row(&entry, session.as_deref(), path, line_no, offset) {
                rows.push(row);
            }
        }
        offset += n as u64;
    }
    Ok((rows, offset))
}

fn index_row(
    entry: &SessionEntry,
    session: Option<&str>,
    path: &Path,
    line_no: u64,
    offset: u64,
) -> Option<IndexRow> {
    let session = session?;
    let path = path.to_str()?;
    let stamp = entry.ts().timestamp_micros();
    let (role, title, agent, body) = match entry {
        SessionEntry::Header(header) => {
            if header.system_prompt.is_empty() {
                return None;
            }
            ("header", None, None, Some(header.system_prompt.clone()))
        }
        SessionEntry::Message(message) => {
            let body = message_text(&message.message);
            if body.is_empty() {
                return None;
            }
            (role_name(message.message.role), None, None, Some(body))
        }
        SessionEntry::Title(title) => ("title", Some(title.title.clone()), None, None),
        SessionEntry::Custom(custom) if crate::list::is_agent_marker(custom) => {
            let agent = custom
                .data
                .get("agent")
                .and_then(serde_json::Value::as_str)?
                .to_owned();
            ("agent", None, Some(agent), None)
        }
        SessionEntry::Compaction(compaction) => {
            if compaction.summary.is_empty() {
                return None;
            }
            ("compaction", None, None, Some(compaction.summary.clone()))
        }
        _ => return None,
    };
    Some(IndexRow {
        session: session.to_owned(),
        entry: entry.id().to_string(),
        path: path.to_owned(),
        line_no,
        offset,
        stamp,
        role: role.to_owned(),
        title,
        agent,
        body,
    })
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::ToolResult => "tool_result",
        Role::System => "system",
    }
}

fn message_text(message: &Message) -> String {
    let mut text = String::new();
    for block in &message.content {
        match block {
            Content::Text { text: body } | Content::Thinking { text: body, .. } => {
                append_text(&mut text, body);
            }
            Content::ToolCall { name, input, .. } => {
                append_text(&mut text, name);
                append_text(&mut text, &input.to_string());
            }
            Content::ToolResultBlock { output, .. } => append_text(&mut text, output),
            _ => {}
        }
    }
    text
}

fn append_text(text: &mut String, part: &str) {
    if part.is_empty() {
        return;
    }
    if !text.is_empty() {
        text.push(' ');
    }
    text.push_str(part);
}

/// The FTS5 match expression for a user query. Every word and quoted
/// phrase must match. A bare word matches as a prefix, so `migration`
/// finds `migrations`, while a quoted phrase matches exactly. Search
/// syntax such as `*` or `NEAR` is taken literally.
fn parse_query(query: &str) -> Result<String, SessionError> {
    let invalid = |reason| SessionError::InvalidQuery {
        query: query.to_owned(),
        reason,
    };
    let mut terms = Vec::new();
    let mut chars = query.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&first) = chars.peek() else {
            break;
        };
        if first == '"' {
            chars.next();
            let mut phrase = String::new();
            let mut closed = false;
            for c in chars.by_ref() {
                if c == '"' {
                    closed = true;
                    break;
                }
                phrase.push(c);
            }
            if !closed {
                return Err(invalid("unclosed quoted phrase"));
            }
            let phrase = phrase.trim();
            if phrase.is_empty() {
                return Err(invalid("empty quoted phrase"));
            }
            terms.push(escape_token(phrase));
            if chars.peek().is_some_and(|c| !c.is_whitespace()) {
                return Err(invalid("quoted phrase must be followed by whitespace"));
            }
        } else {
            let mut term = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                if c == '"' {
                    return Err(invalid("quote inside a term"));
                }
                term.push(c);
                chars.next();
            }
            terms.push(format!("{} *", escape_token(&term)));
        }
    }
    if terms.is_empty() {
        return Err(invalid("query is empty"));
    }
    Ok(terms.join(" "))
}

fn escape_token(token: &str) -> String {
    format!("\"{}\"", token.replace('"', "\"\""))
}

fn search_hit(hit: &IndexHit) -> Option<SearchHit> {
    let path = PathBuf::from(&hit.path);
    let line = read_line_at(&path, hit.offset)?;
    Some(SearchHit {
        path,
        line_no: hit.line_no,
        line,
    })
}

fn read_line_at(path: &Path, offset: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let n = crate::list::read_line_capped(&mut reader, &mut line).ok()?;
    if n == 0 {
        return None;
    }
    let raw = line.strip_suffix(b"\n").unwrap_or(&line);
    Some(String::from_utf8_lossy(raw).into_owned())
}

fn catalog_error(dir: &Path, err: rusqlite::Error) -> SessionError {
    SessionError::Io {
        path: dir.to_path_buf(),
        source: std::io::Error::other(err),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use chrono::{TimeZone, Utc};
    use kage_core::{Content, Message, Role, ToolCallId};
    use tempfile::tempdir;

    use super::*;
    use crate::entry::{
        Compaction, Custom, EntryId, FORMAT_VERSION, Header, MessageEntry, SessionEntry, SessionId,
        SessionTitle,
    };
    use crate::writer::SessionWriter;

    fn fresh_header() -> Header {
        Header {
            version: FORMAT_VERSION,
            session: SessionId::new(),
            id: EntryId::new(),
            ts: Utc::now(),
            cwd: PathBuf::from("/work"),
            model: "anthropic:claude".into(),
            system_prompt: "be helpful".into(),
            parent_session: None,
            backend: None,
            parent_entry: None,
        }
    }

    fn message_entry(role: Role, text: &str) -> SessionEntry {
        SessionEntry::Message(MessageEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            message: Arc::new(Message::new(
                role,
                vec![Content::Text {
                    text: text.to_owned(),
                }],
                None,
            )),
            usage: None,
        })
    }

    fn title_entry(title: &str) -> SessionEntry {
        SessionEntry::Title(SessionTitle {
            id: EntryId::new(),
            ts: Utc::now(),
            title: title.to_owned(),
        })
    }

    fn agent_entry(name: &str) -> SessionEntry {
        SessionEntry::Custom(Custom {
            id: EntryId::new(),
            ts: Utc::now(),
            kind: crate::list::AGENT_ENTRY_KIND.to_owned(),
            data: serde_json::json!({ "agent": name }),
        })
    }

    fn write_session(path: &Path, prompt: &str) {
        let mut w = SessionWriter::create(path, fresh_header()).unwrap();
        w.append(&message_entry(Role::User, prompt)).unwrap();
    }

    #[test]
    fn search_finds_literal_match() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "what is migration about");
        write_session(&dir.path().join("b.jsonl"), "let's add a feature");

        let hits = search(dir.path(), "migration", 100).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].line.contains("migration about"));
    }

    #[test]
    fn a_word_matches_as_a_prefix_but_a_phrase_matches_exactly() {
        let dir = tempfile::tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "add the migrations table");
        assert_eq!(search(dir.path(), "migration", 10).unwrap().len(), 1);
        assert!(search(dir.path(), "\"migration\"", 10).unwrap().is_empty());
    }

    #[test]
    fn an_oversized_line_does_not_hide_the_entries_after_it() {
        use std::io::Write as _;

        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        write_session(&path, "beforeword");
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let huge = vec![b'x'; usize::try_from(crate::MAX_ENTRY_BYTES).unwrap() + 10];
        file.write_all(&huge).unwrap();
        file.write_all(b"\n").unwrap();
        let after = serde_json::to_vec(&message_entry(Role::User, "afterword")).unwrap();
        file.write_all(&after).unwrap();
        file.write_all(b"\n").unwrap();
        drop(file);

        for _ in 0..2 {
            assert_eq!(search(dir.path(), "afterword", 10).unwrap().len(), 1);
            assert_eq!(search(dir.path(), "beforeword", 10).unwrap().len(), 1);
        }
    }

    #[test]
    fn search_returns_empty_for_no_match() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "hello world");
        let hits = search(dir.path(), "absent", 100).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn search_matches_every_term() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "fix bug 1234");
        write_session(&dir.path().join("b.jsonl"), "fix typo");

        let hits = search(dir.path(), "bug 1234", 100).unwrap();
        assert_eq!(hits.len(), 1);
        let hits = search(dir.path(), "fix typo", 100).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].line.contains("fix typo"));
    }

    #[test]
    fn search_skips_non_jsonl_files() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("real.jsonl"), "alpha");
        std::fs::write(dir.path().join("notes.txt"), b"alpha\n").unwrap();
        let hits = search(dir.path(), "alpha", 100).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with("real.jsonl"));
    }

    #[test]
    fn search_sees_an_uppercase_extension() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("REAL.JSONL"), "alpha");
        std::fs::write(dir.path().join("notes.txt"), b"alpha\n").unwrap();
        let hits = search(dir.path(), "alpha", 100).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with("REAL.JSONL"));
    }

    #[test]
    fn search_returns_empty_for_missing_dir() {
        let hits = search(Path::new("/nonexistent/dir/here"), "x", 100).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn hit_can_decode_back_to_entry() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        write_session(&path, "decode me");
        let hits = search(dir.path(), "decode", 100).unwrap();
        let entry = hits[0].entry().expect("decode succeeds");
        assert!(matches!(entry, SessionEntry::Message(_)));
    }

    #[test]
    fn header_system_prompt_is_searchable() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "hi");
        let hits = search(dir.path(), "helpful", 100).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(matches!(hits[0].entry(), Some(SessionEntry::Header(_))));
    }

    #[test]
    fn out_of_range_timestamp_is_searchable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        let mut entry = message_entry(Role::User, "far future");
        if let SessionEntry::Message(message) = &mut entry {
            message.ts = Utc.with_ymd_and_hms(3000, 1, 1, 0, 0, 0).unwrap();
        }
        w.append(&entry).unwrap();
        drop(w);

        let hits = search(dir.path(), "future", 100).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn unclosed_quote_is_rejected() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "hi");
        let err = search(dir.path(), "\"unbalanced", 100).unwrap_err();
        assert!(matches!(err, SessionError::InvalidQuery { .. }));
    }

    #[test]
    fn empty_query_is_rejected() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "hi");
        for query in ["", "   ", "\"\"", "\"   \""] {
            let err = search(dir.path(), query, 100).unwrap_err();
            assert!(
                matches!(err, SessionError::InvalidQuery { .. }),
                "query {query:?} must be rejected"
            );
        }
    }

    #[test]
    fn fts_metacharacters_are_literal() {
        let dir = tempdir().unwrap();
        write_session(
            &dir.path().join("a.jsonl"),
            "literal star * near( token and a quoted hi",
        );

        assert!(search(dir.path(), "*", 100).unwrap().is_empty());
        assert_eq!(search(dir.path(), "NEAR(", 100).unwrap().len(), 1);
        assert_eq!(search(dir.path(), "star", 100).unwrap().len(), 1);
        assert_eq!(search(dir.path(), "a \"quoted hi\"", 100).unwrap().len(), 1);
    }

    #[test]
    fn quote_inside_a_term_is_rejected() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "hi");
        let err = search(dir.path(), "foo\"bar", 100).unwrap_err();
        assert!(matches!(err, SessionError::InvalidQuery { .. }));
    }

    #[test]
    fn search_stops_at_max_hits() {
        let dir = tempdir().unwrap();
        {
            let mut w = SessionWriter::create(dir.path().join("a.jsonl"), fresh_header()).unwrap();
            for i in 0..30 {
                w.append(&message_entry(Role::User, &format!("needle {i}")))
                    .unwrap();
            }
        }
        let hits = search(dir.path(), "needle", 10).unwrap();
        assert_eq!(hits.len(), 10);
    }

    #[test]
    fn search_cap_stops_across_files() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "needle one");
        write_session(&dir.path().join("b.jsonl"), "needle two");
        let hits = search(dir.path(), "needle", 1).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn search_with_zero_cap_returns_no_hits_but_reports_the_total() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "needle");
        let page = search_page(dir.path(), "needle", 0).unwrap();
        assert!(page.hits.is_empty());
        assert_eq!(page.total, 1);
    }

    #[test]
    fn entry_is_searchable_immediately_after_append() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        {
            let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
            w.append(&message_entry(Role::User, "first needle"))
                .unwrap();
        }
        assert_eq!(search(dir.path(), "first", 100).unwrap().len(), 1);

        {
            let mut w = SessionWriter::open(&path).unwrap();
            w.append(&message_entry(Role::User, "second needle"))
                .unwrap();
        }
        assert_eq!(search(dir.path(), "second", 100).unwrap().len(), 1);
    }

    #[test]
    fn rebuild_reproduces_the_same_results() {
        let dir = tempdir().unwrap();
        write_session(&dir.path().join("a.jsonl"), "alpha beta");
        write_session(&dir.path().join("b.jsonl"), "beta gamma");
        let before = search(dir.path(), "beta", 100).unwrap();
        assert_eq!(before.len(), 2);

        for suffix in ["", "-wal", "-shm"] {
            let mut name = dir.path().join(crate::CATALOG_FILE).into_os_string();
            name.push(suffix);
            let _ = std::fs::remove_file(name);
        }

        let after = search(dir.path(), "beta", 100).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn results_are_limited_and_total_is_true() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        let entries: Vec<SessionEntry> = (0..10_000)
            .map(|i| message_entry(Role::User, &format!("needle {i}")))
            .collect();
        w.append_many(&entries).unwrap();
        drop(w);

        let page = search_page(dir.path(), "needle", 25).unwrap();
        assert_eq!(page.hits.len(), 25);
        assert_eq!(page.total, 10_000);
    }

    #[test]
    fn ranking_is_deterministic() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        let stamp = Utc::now();
        for _ in 0..5 {
            let mut entry = message_entry(Role::User, "same");
            if let SessionEntry::Message(message) = &mut entry {
                message.ts = stamp;
            }
            w.append(&entry).unwrap();
        }
        drop(w);

        let first = search(dir.path(), "same", 100).unwrap();
        let second = search(dir.path(), "same", 100).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 5);

        let ids: Vec<String> = first
            .iter()
            .map(|hit| hit.entry().unwrap().id().to_string())
            .collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted, "equal rank and time falls back to entry id");
    }

    #[test]
    fn rank_orders_the_shorter_match_first() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        let older = Utc::now() - chrono::Duration::seconds(60);
        let mut focused = message_entry(Role::User, "needle");
        let mut padded = message_entry(
            Role::User,
            "needle with a great many unrelated filler words around it",
        );
        if let (SessionEntry::Message(focused_entry), SessionEntry::Message(padded_entry)) =
            (&mut focused, &mut padded)
        {
            focused_entry.ts = older;
            padded_entry.ts = Utc::now();
        }
        w.append(&focused).unwrap();
        w.append(&padded).unwrap();
        drop(w);

        let hits = search(dir.path(), "needle", 100).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].entry().unwrap().id(), focused.id());
        assert_eq!(hits[1].entry().unwrap().id(), padded.id());
    }

    #[test]
    fn title_match_ranks_above_body_match() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&message_entry(Role::User, "needle in the body"))
            .unwrap();
        w.append(&title_entry("needle in the title")).unwrap();
        drop(w);

        let hits = search(dir.path(), "needle", 100).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(
            matches!(hits[0].entry(), Some(SessionEntry::Title(_))),
            "the title hit comes first"
        );
    }

    #[test]
    fn agent_name_is_searchable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&agent_entry("reviewer")).unwrap();
        drop(w);

        let hits = search(dir.path(), "reviewer", 100).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(matches!(hits[0].entry(), Some(SessionEntry::Custom(_))));
    }

    #[test]
    fn thinking_tool_inputs_and_results_are_searchable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        let call_id = ToolCallId::new("call-1");
        w.append(&SessionEntry::Message(MessageEntry {
            id: EntryId::new(),
            ts: Utc::now(),
            message: Arc::new(Message::new(
                Role::Assistant,
                vec![
                    Content::Thinking {
                        text: "ponder".into(),
                        signature: None,
                        duration_ms: None,
                    },
                    Content::ToolCall {
                        id: call_id.clone(),
                        name: "grep".into(),
                        input: serde_json::json!({ "pattern": "secret" }),
                    },
                    Content::ToolResultBlock {
                        call_id,
                        output: "found".into(),
                        is_error: false,
                    },
                ],
                None,
            )),
            usage: None,
        }))
        .unwrap();
        drop(w);

        assert_eq!(search(dir.path(), "ponder", 100).unwrap().len(), 1);
        assert_eq!(search(dir.path(), "secret", 100).unwrap().len(), 1);
        assert_eq!(search(dir.path(), "found", 100).unwrap().len(), 1);
    }

    #[test]
    fn compaction_summary_is_searchable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut w = SessionWriter::create(&path, fresh_header()).unwrap();
        w.append(&SessionEntry::Compaction(Compaction {
            id: EntryId::new(),
            ts: Utc::now(),
            kept: 1,
            summarized: 2,
            summary: "rolled up history".into(),
            before: None,
        }))
        .unwrap();
        drop(w);

        assert_eq!(search(dir.path(), "rolled", 100).unwrap().len(), 1);
    }

    #[test]
    fn deleting_a_session_removes_its_hits() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        write_session(&path, "vanishing needle");
        assert_eq!(search(dir.path(), "vanishing", 100).unwrap().len(), 1);

        std::fs::remove_file(&path).unwrap();
        assert!(search(dir.path(), "vanishing", 100).unwrap().is_empty());
    }
}
