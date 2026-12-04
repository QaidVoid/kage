//! The session catalog: the summaries [`crate::list`] returns, kept in an
//! `SQLite` database beside the sessions ([`CATALOG_FILE`]) and keyed by each
//! file's length and mtime.
//!
//! Older builds kept the catalog in another file and wiped any catalog of a
//! schema not their own, so this build seeds its own file from theirs once
//! and leaves theirs alone.
//!
//! Everything in it is derived from the session files. A corrupt or
//! other-version catalog is rebuilt from them, and one that cannot be
//! opened at all only costs a rescan. Several kage processes share it:
//! WAL mode lets them read while one writes, and a listing writes only the
//! rows of the files that changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::error::SessionError;
use crate::list::SessionSummary;

/// The catalog database in a sessions directory. The leading dot and the
/// extension keep it out of every scan for session files.
pub const CATALOG_FILE: &str = ".session-catalog.db";

/// How long a listing waits for another process's write to finish
/// before it skips storing its rows (see [`Catalog::wait_briefly`]).
const LISTING_WAIT: Duration = Duration::from_millis(50);

/// The catalog file of kage 0.7.0 and the builds before this one. Those
/// builds drop every row of a catalog whose schema is not theirs, so a
/// shared host still running one would wipe this build's catalog and cost
/// it a rescan of every session file. This build keeps a file of its own
/// and only seeds it from this one, once.
const SHARED_CATALOG_FILE: &str = ".catalog.db";

/// The schema this build writes. An older catalog is migrated forward
/// one step at a time; a newer one is refused. Bump it when the table
/// changes or when [`SessionSummary`] changes in a way old rows should
/// not be read as.
pub(crate) const SCHEMA_VERSION: i32 = 6;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS session (
        path TEXT PRIMARY KEY,
        id TEXT NOT NULL,
        size INTEGER NOT NULL,
        mtime INTEGER,
        cwd TEXT NOT NULL,
        created_at TEXT NOT NULL,
        agent TEXT,
        summary TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS session_id ON session (id);
    CREATE TABLE IF NOT EXISTS scan (
        path TEXT PRIMARY KEY,
        byte_offset INTEGER NOT NULL,
        mtime INTEGER
    );
    CREATE VIRTUAL TABLE IF NOT EXISTS session_text USING fts5(
        title,
        agent,
        body,
        session_id UNINDEXED,
        entry_id UNINDEXED,
        file_path UNINDEXED,
        line_no UNINDEXED,
        byte_offset UNINDEXED,
        stamp UNINDEXED,
        role UNINDEXED,
        tokenize = 'unicode61'
    );
";

/// The step from each earlier schema version to the next, indexed by
/// target version minus two: entry `n` migrates version `n + 1` to
/// `n + 2`. Rows are dropped where [`SessionSummary`] changed shape, so
/// the files are summarized again, and the last step adds the search
/// tables.
const MIGRATIONS: &[&str] = &[
    "DELETE FROM session;",
    "DELETE FROM session;",
    "DELETE FROM session;",
    "CREATE TABLE IF NOT EXISTS scan (
        path TEXT PRIMARY KEY,
        byte_offset INTEGER NOT NULL,
        mtime INTEGER
    );
    CREATE VIRTUAL TABLE IF NOT EXISTS session_text USING fts5(
        title,
        agent,
        body,
        session_id UNINDEXED,
        entry_id UNINDEXED,
        file_path UNINDEXED,
        line_no UNINDEXED,
        byte_offset UNINDEXED,
        stamp UNINDEXED,
        role UNINDEXED,
        tokenize = 'unicode61'
    );",
    // The summaries gained first_user_prompt, so old rows are read
    // again from their files.
    "DELETE FROM session;",
];

const _: () = assert!(MIGRATIONS.len() == (SCHEMA_VERSION - 1) as usize);

/// Why a catalog could not be opened. A newer schema is told apart from
/// an I/O or corruption failure because it must be refused, not
/// rebuilt.
enum OpenError {
    Newer(i32),
    Sqlite(rusqlite::Error),
}

impl From<rusqlite::Error> for OpenError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

/// One file's summary with the length and mtime it was taken at.
pub(crate) type Row = (u64, Option<SystemTime>, SessionSummary);

/// One searchable entry staged for the full-text index.
pub(crate) struct IndexRow {
    /// Session id from the file's header.
    pub(crate) session: String,
    /// Entry id.
    pub(crate) entry: String,
    /// Session file the entry belongs to.
    pub(crate) path: String,
    /// 1-based line number in the session file.
    pub(crate) line_no: u64,
    /// Byte offset where the entry's line begins.
    pub(crate) offset: u64,
    /// Entry timestamp in microseconds since the Unix epoch.
    pub(crate) stamp: i64,
    /// Entry role, or `header`, `title`, `agent` and `compaction` for
    /// those entries.
    pub(crate) role: String,
    /// Session title, for a title entry.
    pub(crate) title: Option<String>,
    /// Agent name, for an agent marker entry.
    pub(crate) agent: Option<String>,
    /// Searchable system prompt, message, thinking, tool or summary text.
    pub(crate) body: Option<String>,
}

/// One hit from the full-text index, before its line is read from disk.
pub(crate) struct IndexHit {
    /// Session file the entry belongs to.
    pub(crate) path: String,
    /// 1-based line number in the session file.
    pub(crate) line_no: u64,
    /// Byte offset where the entry's line begins.
    pub(crate) offset: u64,
}

/// An open catalog.
pub(crate) struct Catalog {
    conn: Connection,
}

impl Catalog {
    /// Opens the catalog of `dir`, creating it when missing, migrating an
    /// older schema forward and rebuilding one that is corrupt. `Ok(None)`
    /// when it cannot be opened, such as a busy lock, a full disk or a
    /// read-only directory: only corruption deletes a catalog, since
    /// another process may be using it. A catalog written by a newer
    /// build is refused with [`SessionError::CatalogVersion`] instead of
    /// being rebuilt.
    pub(crate) fn open(dir: &Path) -> Result<Option<Self>, SessionError> {
        let path = dir.join(CATALOG_FILE);
        if !path.exists() {
            seed_from_shared(dir, &path);
        }
        match Self::open_at(&path) {
            Ok(catalog) => Ok(Some(catalog)),
            Err(OpenError::Newer(found)) => Err(SessionError::CatalogVersion {
                path,
                found,
                supported: SCHEMA_VERSION,
            }),
            Err(OpenError::Sqlite(err)) if is_corrupt(&err) => Ok(Self::rebuild(dir)),
            Err(OpenError::Sqlite(_)) => Ok(None),
        }
    }

    /// Replaces the catalog of `dir`, which a connection found corrupt.
    /// Another process may have rebuilt the catalog already, so a fresh
    /// connection that checks clean keeps it; only one that still finds
    /// corruption is replaced. A database `SQLite` can open is replaced
    /// through its backup interface, so the `-wal` and `-shm` files
    /// another connection holds survive. A file that is not a database
    /// at all is removed. A catalog of a newer schema is left alone.
    pub(crate) fn rebuild(dir: &Path) -> Option<Self> {
        let path = dir.join(CATALOG_FILE);
        match Self::open_at(&path)
            .and_then(|catalog| catalog.check().map(|()| catalog).map_err(OpenError::Sqlite))
        {
            Ok(catalog) => return Some(catalog),
            Err(OpenError::Newer(_)) => return None,
            Err(OpenError::Sqlite(err)) if !is_corrupt(&err) => return None,
            Err(OpenError::Sqlite(_)) => {}
        }
        replace_corrupt(&path).ok()?;
        Self::open_at(&path).ok()
    }

    /// Whether `dir` holds a catalog, this build's or the one
    /// [`Self::open`] seeds it from.
    pub(crate) fn exists_in(dir: &Path) -> bool {
        dir.join(CATALOG_FILE).exists() || dir.join(SHARED_CATALOG_FILE).exists()
    }

    /// Opens the catalog of `dir` only if one exists, never creating it.
    pub(crate) fn open_existing(dir: &Path) -> Option<Self> {
        let path = dir.join(CATALOG_FILE);
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        conn.busy_timeout(Duration::from_secs(5)).ok()?;
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .ok()?;
        (version == SCHEMA_VERSION).then_some(Self { conn })
    }

    /// Creates an empty in-memory catalog, used for search when the
    /// sessions directory cannot hold a catalog file.
    pub(crate) fn in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(Self { conn })
    }

    fn open_at(path: &Path) -> Result<Self, OpenError> {
        if !path.exists() {
            create_private(path);
        }
        let mut conn = Connection::open(path)?;
        restrict(path);
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let version = |conn: &Connection| -> rusqlite::Result<i32> {
            conn.pragma_query_value(None, "user_version", |row| row.get(0))
        };
        let found = version(&conn)?;
        if found > SCHEMA_VERSION {
            return Err(OpenError::Newer(found));
        }
        if found != SCHEMA_VERSION {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let found = version(&tx)?;
            if found > SCHEMA_VERSION {
                return Err(OpenError::Newer(found));
            }
            if found <= 0 {
                tx.execute_batch(
                    "DROP TABLE IF EXISTS session;
                     DROP TABLE IF EXISTS scan;
                     DROP TABLE IF EXISTS session_text;",
                )?;
                tx.execute_batch(SCHEMA)?;
            } else {
                for target in (found + 1)..=SCHEMA_VERSION {
                    let step = usize::try_from(target - 2).expect("schema version fits in usize");
                    tx.execute_batch(MIGRATIONS[step])?;
                }
            }
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    /// Fails with a corruption error unless an integrity check of the
    /// database comes back clean.
    fn check(&self) -> rusqlite::Result<()> {
        let verdict: String = self
            .conn
            .pragma_query_value(None, "quick_check", |row| row.get(0))?;
        if verdict == "ok" {
            return Ok(());
        }
        Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some(verdict),
        ))
    }

    /// Every row, by file path. A row whose summary no longer decodes is
    /// left out, so its file is summarized again.
    pub(crate) fn rows(&self) -> rusqlite::Result<HashMap<PathBuf, Row>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, size, mtime, summary FROM session")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (path, size, mtime, summary) = row?;
            let Ok(summary) = serde_json::from_str::<SessionSummary>(&summary) else {
                continue;
            };
            let size = u64::try_from(size).unwrap_or_default();
            out.insert(PathBuf::from(path), (size, mtime.map(from_nanos), summary));
        }
        Ok(out)
    }

    /// Makes this connection give up after [`LISTING_WAIT`] when another
    /// process holds the write lock, instead of the usual five seconds. A
    /// listing writes rows only to spare the next process a rescan of the
    /// files that changed, which is not worth stalling a picker for.
    pub(crate) fn wait_briefly(&self) {
        let _ = self.conn.busy_timeout(LISTING_WAIT);
    }

    /// Stores the rows of `changed` and drops those of `removed`, in one
    /// transaction. A path that is not UTF-8 is not stored, so its file is
    /// summarized again by the next process.
    pub(crate) fn write<'a>(
        &mut self,
        changed: impl IntoIterator<Item = (&'a Path, &'a Row)>,
        removed: impl IntoIterator<Item = &'a Path>,
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut put = tx.prepare_cached(
                "INSERT OR REPLACE INTO session
                     (path, id, size, mtime, cwd, created_at, agent, summary)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (path, (size, mtime, summary)) in changed {
                let (Some(path), Some(cwd)) = (path.to_str(), summary.cwd.to_str()) else {
                    continue;
                };
                let Ok(json) = serde_json::to_string(summary) else {
                    continue;
                };
                put.execute(params![
                    path,
                    summary.id.to_string(),
                    i64::try_from(*size).unwrap_or(i64::MAX),
                    mtime.and_then(to_nanos),
                    cwd,
                    summary.created_at.to_rfc3339(),
                    summary.agent,
                    json,
                ])?;
            }
            let mut drop = tx.prepare_cached("DELETE FROM session WHERE path = ?1")?;
            for path in removed {
                if let Some(path) = path.to_str() {
                    drop.execute([path])?;
                }
            }
        }
        tx.commit()
    }

    /// Gives the rows of the files `moved` (from, to) their new paths, so
    /// the moved files are not summarized again. Size and mtime stay, as
    /// a rename keeps both.
    pub(crate) fn relocate(&mut self, moved: &[(PathBuf, PathBuf)]) -> rusqlite::Result<()> {
        // Taking the write lock first lets the busy timeout wait out
        // another writer, which upgrading a read could not.
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut get = tx.prepare_cached("SELECT summary FROM session WHERE path = ?1")?;
            let mut put = tx.prepare_cached(
                "UPDATE OR REPLACE session SET path = ?2, summary = ?3 WHERE path = ?1",
            )?;
            for (from, to) in moved {
                let (Some(from), Some(to_text)) = (from.to_str(), to.to_str()) else {
                    continue;
                };
                let Some(json) = get
                    .query_row([from], |row| row.get::<_, String>(0))
                    .optional()?
                else {
                    continue;
                };
                let Ok(mut summary) = serde_json::from_str::<SessionSummary>(&json) else {
                    continue;
                };
                summary.path.clone_from(to);
                let Ok(json) = serde_json::to_string(&summary) else {
                    continue;
                };
                put.execute(params![from, to_text, json])?;
            }
        }
        tx.commit()
    }

    /// Whether `path` records an agent, from its row, when the row was
    /// taken at `size` and `mtime`. `None` when the row is missing or
    /// stale.
    pub(crate) fn is_agent(
        &self,
        path: &Path,
        size: u64,
        mtime: Option<SystemTime>,
    ) -> Option<bool> {
        let (stored_size, stored_mtime, agent) = self
            .conn
            .query_row(
                "SELECT size, mtime, agent FROM session WHERE path = ?1",
                [path.to_str()?],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .ok()??;
        let fresh = u64::try_from(stored_size).ok() == Some(size)
            && stored_mtime == mtime.and_then(to_nanos);
        fresh.then_some(agent.is_some())
    }

    /// The byte offset and mtime at which each file was last indexed.
    pub(crate) fn indexed_files(
        &self,
    ) -> rusqlite::Result<HashMap<PathBuf, (u64, Option<SystemTime>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, byte_offset, mtime FROM scan")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (path, offset, mtime) = row?;
            out.insert(
                PathBuf::from(path),
                (
                    u64::try_from(offset).unwrap_or_default(),
                    mtime.map(from_nanos),
                ),
            );
        }
        Ok(out)
    }

    /// Replaces the indexed rows of `path` with `rows`, recording the
    /// byte offset and mtime they were read at. Another process that
    /// indexed the same version first makes this a no-op.
    pub(crate) fn replace_index(
        &mut self,
        path: &Path,
        offset: u64,
        mtime: Option<SystemTime>,
        rows: &[IndexRow],
    ) -> rusqlite::Result<()> {
        let Some(path_text) = path.to_str() else {
            return Ok(());
        };
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let mtime = mtime.and_then(to_nanos);
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = tx
            .query_row(
                "SELECT byte_offset, mtime FROM scan WHERE path = ?1",
                [path_text],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
            .optional()?;
        if current == Some((offset, mtime)) {
            tx.commit()?;
            return Ok(());
        }
        tx.execute("DELETE FROM session_text WHERE file_path = ?1", [path_text])?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO session_text
                     (title, agent, body, session_id, entry_id, file_path,
                      line_no, byte_offset, stamp, role)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            for row in rows {
                insert.execute(params![
                    row.title,
                    row.agent,
                    row.body,
                    row.session,
                    row.entry,
                    row.path,
                    i64::try_from(row.line_no).unwrap_or(i64::MAX),
                    i64::try_from(row.offset).unwrap_or(i64::MAX),
                    row.stamp,
                    row.role,
                ])?;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO scan (path, byte_offset, mtime) VALUES (?1, ?2, ?3)",
            params![path_text, offset, mtime],
        )?;
        tx.commit()
    }

    /// Drops every indexed row and scan record of `paths`.
    pub(crate) fn remove_index(&mut self, paths: &[PathBuf]) -> rusqlite::Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for path in paths {
            let Some(path) = path.to_str() else {
                continue;
            };
            tx.execute("DELETE FROM session_text WHERE file_path = ?1", [path])?;
            tx.execute("DELETE FROM scan WHERE path = ?1", [path])?;
        }
        tx.commit()
    }

    /// The best `limit` matches of `query` in rank order, with the total
    /// number of matching entries before the limit.
    pub(crate) fn search_index(
        &self,
        query: &str,
        limit: usize,
    ) -> rusqlite::Result<(Vec<IndexHit>, usize)> {
        let total: i64 = self.conn.query_row(
            "SELECT count(*) FROM session_text WHERE session_text MATCH ?1",
            [query],
            |row| row.get(0),
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT file_path, line_no, byte_offset
             FROM session_text
             WHERE session_text MATCH ?1
             ORDER BY (title IS NOT NULL) DESC,
                      (agent IS NOT NULL) DESC,
                      bm25(session_text, 10.0, 5.0, 1.0),
                      stamp DESC,
                      entry_id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![query, i64::try_from(limit).unwrap_or(i64::MAX)],
            |row| {
                Ok(IndexHit {
                    path: row.get(0)?,
                    line_no: u64::try_from(row.get::<_, i64>(1)?).unwrap_or_default(),
                    offset: u64::try_from(row.get::<_, i64>(2)?).unwrap_or_default(),
                })
            },
        )?;
        let mut hits = Vec::new();
        for row in rows {
            hits.push(row?);
        }
        Ok((hits, usize::try_from(total).unwrap_or(usize::MAX)))
    }
}

fn replace_corrupt(path: &Path) -> rusqlite::Result<()> {
    let source = Connection::open_in_memory()?;
    source.execute_batch(SCHEMA)?;
    source.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    let mut dest = match Connection::open(path) {
        Ok(dest) => dest,
        Err(err) if err.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => {
            remove_catalog_files(path);
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    dest.busy_timeout(Duration::from_secs(5))?;
    let replaced = (|| {
        let backup = rusqlite::backup::Backup::new(&source, &mut dest)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match backup.step(100)? {
                rusqlite::backup::StepResult::Done => return Ok(()),
                _ if Instant::now() >= deadline => {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        None,
                    ));
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    })();
    drop(dest);
    match replaced {
        Ok(()) => Ok(()),
        Err(err) if err.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => {
            remove_catalog_files(path);
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn remove_catalog_files(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.to_path_buf().into_os_string();
        name.push(suffix);
        let _ = std::fs::remove_file(name);
    }
}

/// Whether `err` says the catalog file is damaged or not a database, the
/// only errors that justify deleting it.
pub(crate) fn is_corrupt(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

fn to_nanos(time: SystemTime) -> Option<i64> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since.as_nanos()).ok()
}

fn from_nanos(nanos: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(u64::try_from(nanos).unwrap_or_default())
}

/// Copies the [`SHARED_CATALOG_FILE`] of `dir` to `path`, so moving to a
/// file of its own costs no rescan. Only a catalog of a schema this build
/// migrates from is copied. The copy is written beside `path` and linked
/// into place, so two processes seeding at once cannot clobber each
/// other's catalog. A failed copy leaves nothing behind and only costs
/// that rescan.
fn seed_from_shared(dir: &Path, path: &Path) {
    let shared = dir.join(SHARED_CATALOG_FILE);
    if !shared.exists() {
        return;
    }
    let Ok(source) = Connection::open_with_flags(
        &shared,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return;
    };
    let _ = source.busy_timeout(Duration::from_secs(5));
    let version = source
        .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
        .unwrap_or_default();
    if !(2..=SCHEMA_VERSION).contains(&version) {
        return;
    }
    let mut seed = path.to_path_buf().into_os_string();
    seed.push(format!(".seed-{}", std::process::id()));
    let seed = PathBuf::from(seed);
    let _ = std::fs::remove_file(&seed);
    create_private(&seed);
    let Some(target) = seed.to_str() else {
        let _ = std::fs::remove_file(&seed);
        return;
    };
    if source.execute("VACUUM INTO ?1", [target]).is_ok() {
        let _ = std::fs::hard_link(&seed, path);
    }
    let _ = std::fs::remove_file(&seed);
}

/// Creates the empty catalog file readable by the owner only, before
/// `SQLite` opens it: the catalog quotes prompts. `SQLite` gives the `-wal`
/// and `-shm` files it creates later the same permissions.
fn create_private(path: &Path) {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let _ = options.open(path);
}

/// Narrows the catalog and its `-wal` and `-shm` to their owner again, in
/// case `SQLite` created them itself after another process removed the
/// catalog.
fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for suffix in ["", "-wal", "-shm"] {
            let mut name = path.to_path_buf().into_os_string();
            name.push(suffix);
            let _ = std::fs::set_permissions(name, std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tables a catalog of `version` had, oldest shape first: the
    /// scan and search tables arrived with version 5.
    fn old_schema(version: i32) -> &'static str {
        if version >= 5 {
            "
        CREATE TABLE session (
            path TEXT PRIMARY KEY,
            id TEXT NOT NULL,
            size INTEGER NOT NULL,
            mtime INTEGER,
            cwd TEXT NOT NULL,
            created_at TEXT NOT NULL,
            agent TEXT,
            summary TEXT NOT NULL
        );
        CREATE INDEX session_id ON session (id);
        CREATE TABLE scan (
            path TEXT PRIMARY KEY,
            byte_offset INTEGER NOT NULL,
            mtime INTEGER
        );
        CREATE VIRTUAL TABLE session_text USING fts5(
            title,
            agent,
            body,
            session_id UNINDEXED,
            entry_id UNINDEXED,
            file_path UNINDEXED,
            line_no UNINDEXED,
            byte_offset UNINDEXED,
            stamp UNINDEXED,
            role UNINDEXED,
            tokenize = 'unicode61'
        );
        "
        } else {
            "
        CREATE TABLE session (
            path TEXT PRIMARY KEY,
            id TEXT NOT NULL,
            size INTEGER NOT NULL,
            mtime INTEGER,
            cwd TEXT NOT NULL,
            created_at TEXT NOT NULL,
            agent TEXT,
            summary TEXT NOT NULL
        );
        CREATE INDEX session_id ON session (id);
        "
        }
    }

    fn old_catalog(dir: &Path, version: i32) {
        let path = dir.join(CATALOG_FILE);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(old_schema(version)).unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        conn.execute(
            "INSERT INTO session
                 (path, id, size, mtime, cwd, created_at, agent, summary)
             VALUES ('/s/a.jsonl', 'a', 1, NULL, '/s', 'now', NULL, '{}')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn every_older_schema_migrates_forward() {
        for version in 1..SCHEMA_VERSION {
            let dir = tempfile::tempdir().unwrap();
            old_catalog(dir.path(), version);
            let catalog = Catalog::open(dir.path())
                .unwrap()
                .expect("an older catalog opens");
            assert!(
                catalog.rows().unwrap().is_empty(),
                "version {version} kept rows whose summary shape changed"
            );
            assert!(
                catalog.indexed_files().is_ok(),
                "version {version} has the scan table"
            );
            assert!(
                catalog.search_index("anything", 1).is_ok(),
                "version {version} has the search table"
            );
            drop(catalog);
            assert!(
                Catalog::open_existing(dir.path()).is_some(),
                "version {version} was recorded as current"
            );
        }
    }

    #[test]
    fn a_newer_schema_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CATALOG_FILE);
        let newer = SCHEMA_VERSION + 1;
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", newer)
            .unwrap();

        match Catalog::open(dir.path()) {
            Err(SessionError::CatalogVersion {
                path: named,
                found,
                supported,
            }) => {
                assert_eq!(named, path);
                assert_eq!(found, newer);
                assert_eq!(supported, SCHEMA_VERSION);
            }
            Ok(_) => panic!("a newer catalog must be refused"),
            Err(err) => panic!("wrong error: {err}"),
        }
        assert!(Catalog::rebuild(dir.path()).is_none());

        let conn = Connection::open(&path).unwrap();
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, newer, "the newer catalog was not replaced");
    }
}
