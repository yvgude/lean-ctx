use rusqlite::{Connection, params};
use std::path::PathBuf;
use std::sync::Mutex;

use super::data_dir::lean_ctx_data_dir;

struct CachedConnection {
    path: PathBuf,
    connection: Option<Connection>,
}

impl CachedConnection {
    fn new() -> Self {
        let path = db_path();
        let connection = open_db_at(&path);
        Self { path, connection }
    }

    fn current(&mut self) -> Option<&Connection> {
        let path = db_path();
        if path != self.path {
            self.connection = open_db_at(&path);
            self.path = path;
        }
        self.connection.as_ref()
    }
}

static DB: std::sync::LazyLock<Mutex<CachedConnection>> =
    std::sync::LazyLock::new(|| Mutex::new(CachedConnection::new()));

/// Default maximum on-disk size for the archive FTS database. Overridable via
/// `LEAN_CTX_ARCHIVE_DB_MAX_MB`. Without enforcement this DB grew unbounded
/// (observed 576 MB in the field — see EPIC 6 / #2364).
const DEFAULT_MAX_DB_MB: u64 = 500;

/// Run cap enforcement roughly every N inserts to amortize the VACUUM cost.
const ENFORCE_EVERY_N_INSERTS: usize = 200;

/// If the `-wal` sidecar ever exceeds this size, force a TRUNCATE checkpoint on
/// the next write regardless of insert count. This bounds the footprint when a
/// concurrent reader in another lean-ctx process has been holding back
/// autocheckpoint (observed 256 MB WAL caused by a stale/orphaned daemon).
const WAL_TRUNCATE_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

fn max_db_bytes() -> u64 {
    std::env::var("LEAN_CTX_ARCHIVE_DB_MAX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|m| *m > 0)
        .unwrap_or(DEFAULT_MAX_DB_MB)
        .saturating_mul(1024 * 1024)
}

fn db_path() -> PathBuf {
    lean_ctx_data_dir()
        .unwrap_or_else(|_| PathBuf::from(".lean-ctx"))
        .join("archives")
        .join("index.db")
}

/// Current on-disk size of the archive DB in bytes (including WAL). Used by
/// `doctor` to surface the footprint budget.
pub fn db_size_bytes() -> u64 {
    let base = db_path();
    let mut total = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let p = if suffix.is_empty() {
            base.clone()
        } else {
            PathBuf::from(format!("{}{suffix}", base.display()))
        };
        if let Ok(meta) = std::fs::metadata(&p) {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Current size of just the `-wal` sidecar file in bytes.
fn wal_bytes() -> u64 {
    let wal = PathBuf::from(format!("{}-wal", db_path().display()));
    std::fs::metadata(&wal).map_or(0, |m| m.len())
}

/// Maximum attempts to open the DB when hitting transient WAL lock contention.
/// Mirrors the retry strategy in `property_graph::CodeGraph::open` (#1409).
const DB_OPEN_MAX_ATTEMPTS: u32 = 8;

#[cfg(test)]
fn open_db() -> Option<Connection> {
    let path = db_path();
    open_db_at(&path)
}

fn open_db_at(path: &std::path::Path) -> Option<Connection> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // #1409: Multiple MCP stdio processes (Devin/Windsurf) can race on WAL init.
    // PRAGMA journal_mode=WAL + CREATE TABLE can fail with SQLITE_BUSY even with
    // busy_timeout set, because the busy handler is not invoked for initial schema
    // DDL (same issue as graph.db — see property_graph/mod.rs:92). Retry with
    // exponential backoff.
    for attempt in 0..DB_OPEN_MAX_ATTEMPTS {
        match try_open_db(&path) {
            Ok(conn) => return Some(conn),
            Err(e) => {
                if attempt + 1 < DB_OPEN_MAX_ATTEMPTS && is_transient_sqlite_error(&e) {
                    std::thread::sleep(std::time::Duration::from_millis(
                        50 * u64::from(attempt + 1),
                    ));
                    continue;
                }
                tracing::warn!(
                    "archive_fts: failed to open index.db after {} attempts: {e}",
                    attempt + 1
                );
                return None;
            }
        }
    }
    None
}

fn try_open_db(path: &std::path::Path) -> Result<Connection, rusqlite::Error> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA busy_timeout=10000;
         PRAGMA wal_autocheckpoint=1000;
         CREATE TABLE IF NOT EXISTS archive_meta (
             archive_id TEXT PRIMARY KEY,
             tool TEXT NOT NULL,
             command TEXT NOT NULL,
             created_at TEXT NOT NULL
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS archive_fts USING fts5(
             tool,
             command,
             content,
             archive_id UNINDEXED
         );
         CREATE TABLE IF NOT EXISTS archive_project (
             archive_id TEXT NOT NULL,
             project TEXT NOT NULL,
             PRIMARY KEY (archive_id, project)
         );",
    )?;
    invalidate_unadmitted_rows(&conn)?;
    Ok(conn)
}

/// `user_version` from which every indexed row was admitted by the context
/// gateway before it was stored (G5).
const ADMITTED_SCHEMA_VERSION: i64 = 1;

/// Rows indexed before archives were admitted can hold raw credentials. They
/// are derived data — the archive files stay and recovery re-admits them — so
/// the index drops them once instead of serving their snippets (G5, E3).
fn invalidate_unadmitted_rows(conn: &Connection) -> Result<(), rusqlite::Error> {
    let version = |conn: &Connection| -> Result<i64, rusqlite::Error> {
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
    };
    if version(conn)? >= ADMITTED_SCHEMA_VERSION {
        return Ok(());
    }
    // Re-checked under the write lock: another process may have migrated
    // (and indexed admitted rows) in between.
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let migrated = (|| {
        if version(conn)? < ADMITTED_SCHEMA_VERSION {
            conn.execute_batch(&format!(
                "DELETE FROM archive_fts;
                 DELETE FROM archive_meta;
                 PRAGMA user_version = {ADMITTED_SCHEMA_VERSION};"
            ))?;
        }
        conn.execute_batch("COMMIT")
    })();
    if migrated.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    migrated
}

fn is_transient_sqlite_error(e: &rusqlite::Error) -> bool {
    use rusqlite::ffi;
    matches!(
        e,
        rusqlite::Error::SqliteFailure(
            ffi::Error {
                code: ffi::ErrorCode::DatabaseBusy | ffi::ErrorCode::DatabaseLocked,
                ..
            },
            _
        )
    )
}

pub fn index_entry(archive_id: &str, tool: &str, command: &str, content: &str) {
    // Source-bound archives must never enter the persistent, unattributed FTS
    // corpus, including when metadata is missing or an older caller indexes one.
    if archive_id.len() == 64 || super::archive::is_protected(archive_id) {
        return;
    }
    // Rows are served only to the projects that stored them (AP05-G4); rows
    // indexed before 3.11.5 name no project and are never served.
    let Some(partition) = super::archive::current_partition() else {
        return;
    };
    let Some(mut guard) = DB.lock().ok() else {
        return;
    };
    let Some(conn) = guard.current() else {
        return;
    };
    let _ = conn.execute(
        "INSERT OR IGNORE INTO archive_project (archive_id, project) VALUES (?1, ?2)",
        params![archive_id, partition],
    );

    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM archive_meta WHERE archive_id = ?1",
            params![archive_id],
            |_| Ok(true),
        )
        .unwrap_or(false);

    if exists {
        return;
    }

    let created_at = lean_ctx_time::UtcDateTime::now().to_rfc3339();
    let _ = conn.execute(
        "INSERT OR IGNORE INTO archive_meta (archive_id, tool, command, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![archive_id, tool, command, created_at],
    );
    let _ = conn.execute(
        "INSERT INTO archive_fts (archive_id, tool, command, content) VALUES (?1, ?2, ?3, ?4)",
        params![archive_id, tool, command, content],
    );

    // Amortized cap enforcement: only check periodically, since size checks +
    // VACUUM are not free.
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM archive_meta", [], |row| row.get(0))
        .unwrap_or(0);
    if (count as usize).is_multiple_of(ENFORCE_EVERY_N_INSERTS) {
        enforce_cap_locked(conn);
    }

    // Bound the WAL even between cap-enforcement passes: if a concurrent reader
    // held back autocheckpoint and the sidecar ballooned, try to reclaim it now.
    // #1409: best-effort — don't block on lock contention from stale processes.
    if wal_bytes() > WAL_TRUNCATE_THRESHOLD_BYTES {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    }
}

/// Bytes the database needs for its content: pages in use, without free pages
/// and without the WAL, which can hold a second copy of the whole file (#2378).
fn live_bytes(conn: &Connection) -> Option<u64> {
    let pragma = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).ok();
    let used = pragma("PRAGMA page_count")?.saturating_sub(pragma("PRAGMA freelist_count")?);
    u64::try_from(used.saturating_mul(pragma("PRAGMA page_size")?)).ok()
}

/// Drops the FTS5 delete markers, which otherwise keep the space of removed
/// entries until a merge happens to reach them (#2378).
fn merge_deleted(conn: &Connection) -> bool {
    conn.execute_batch("INSERT INTO archive_fts(archive_fts) VALUES('optimize');")
        .is_ok()
}

/// Gives free pages and the WAL back to the file system. VACUUM writes the new
/// file through the WAL, so the WAL is truncated after it as well.
fn shrink_files(conn: &Connection) {
    // Best-effort: skip if another process holds the WAL lock.
    if conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .is_ok()
        && conn.execute_batch("VACUUM;").is_ok()
    {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
}

/// Enforces the on-disk size cap: first reclaims space that holds no entry,
/// then deletes the oldest archive entries (by `created_at`) in batches until
/// the content is back under budget. Operates on an already-locked connection.
///
/// #1409: VACUUM and checkpoint are best-effort — if they fail with BUSY (another
/// process holds the WAL), we skip them rather than blocking tool calls. The cap
/// enforcement (deletes) still runs; space reclamation happens on the next
/// successful pass.
fn enforce_cap_locked(conn: &Connection) {
    let cap = max_db_bytes();
    if db_size_bytes() <= cap {
        return;
    }
    // Without the merge the size is overstated, and deleting would go too far.
    if !merge_deleted(conn) {
        return;
    }
    for _ in 0..50 {
        if live_bytes(conn).is_none_or(|live| live <= cap) {
            break;
        }
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM archive_meta", [], |row| row.get(0))
            .unwrap_or(0);
        if count == 0 {
            break;
        }
        let batch = (count / 10).max(50);
        let ids: Vec<String> = conn
            .prepare("SELECT archive_id FROM archive_meta ORDER BY created_at ASC")
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                Ok(rows.flatten().collect::<Vec<_>>())
            })
            .unwrap_or_default();
        if ids.is_empty() {
            break;
        }
        let mut deleted = 0;
        for id in &ids {
            if super::archive::is_protected(id) {
                continue;
            }
            let _ = conn.execute(
                "DELETE FROM archive_meta WHERE archive_id = ?1",
                params![id],
            );
            let _ = conn.execute("DELETE FROM archive_fts WHERE archive_id = ?1", params![id]);
            let _ = conn.execute(
                "DELETE FROM archive_project WHERE archive_id = ?1",
                params![id],
            );
            super::archive::remove_files(id);
            deleted += 1;
            if deleted >= batch {
                break;
            }
        }
        if deleted == 0 {
            break;
        }
        if !merge_deleted(conn) {
            break;
        }
    }
    shrink_files(conn);
}

/// Public entry point to enforce the archive DB size cap on demand (e.g. from
/// idle maintenance or `doctor`). Returns the resulting size in bytes.
pub fn enforce_cap() -> u64 {
    if let Ok(mut guard) = DB.lock()
        && let Some(conn) = guard.current()
    {
        enforce_cap_locked(conn);
    }
    db_size_bytes()
}

pub fn remove_entry(archive_id: &str) {
    let Some(mut guard) = DB.lock().ok() else {
        return;
    };
    let Some(conn) = guard.current() else {
        return;
    };
    let _ = conn.execute(
        "DELETE FROM archive_meta WHERE archive_id = ?1",
        params![archive_id],
    );
    let _ = conn.execute(
        "DELETE FROM archive_fts WHERE archive_id = ?1",
        params![archive_id],
    );
    let _ = conn.execute(
        "DELETE FROM archive_project WHERE archive_id = ?1",
        params![archive_id],
    );
}

#[derive(Debug, Clone)]
pub struct FtsResult {
    pub archive_id: String,
    pub tool: String,
    pub command: String,
    pub snippet: String,
    pub rank: f64,
}

pub fn search(query: &str, limit: usize) -> Vec<FtsResult> {
    super::legacy_adoption::auto_adopt_archives();
    super::policy::runtime::with_source_view(|| search_current(query, limit)).unwrap_or_default()
}

fn search_current(query: &str, limit: usize) -> Vec<FtsResult> {
    let results = search_admitted(query, limit);
    if super::policy::runtime::is_active() {
        return results;
    }
    let legacy = super::archive::current_partition()
        .and_then(|partition| {
            with_legacy_index(|conn| search_partition(conn, query, limit, &partition))
        })
        .unwrap_or_default();
    // BM25 scores from different corpora are not comparable. Interleave by
    // within-corpus position, with admitted results first at an equal position.
    let mut ranked: Vec<_> = results
        .into_iter()
        .enumerate()
        .map(|(i, r)| (i, 0, r))
        .chain(legacy.into_iter().enumerate().map(|(i, r)| (i, 1, r)))
        .collect();
    ranked.sort_by_key(|(position, corpus, _)| (*position, *corpus));
    ranked
        .into_iter()
        .take(limit)
        .map(|(_, _, result)| result)
        .collect()
}

fn search_admitted(query: &str, limit: usize) -> Vec<FtsResult> {
    let entries = super::archive::admitted_entries(None);
    if entries.is_empty() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_in_memory() else {
        return Vec::new();
    };
    if conn
        .execute_batch(
            "CREATE VIRTUAL TABLE archive_fts USING fts5(tool, command, content, archive_id UNINDEXED)",
        )
        .is_err()
    {
        return Vec::new();
    }
    // Hidden archives never contribute snippets, terms, ranking or counts.
    for (entry, content) in entries {
        if conn
            .execute(
                "INSERT INTO archive_fts (archive_id,tool,command,content) VALUES (?1,?2,?3,?4)",
                params![entry.id, entry.tool, entry.command, content],
            )
            .is_err()
        {
            return Vec::new();
        }
    }
    search_connection(&conn, query, limit)
}

/// Remove only derived index rows from the reserved bound-archive namespace.
/// The transaction keeps obsolete rows out of both snippets and BM25 statistics,
/// even when another process still has the database open. Archive files remain.
fn with_legacy_index<T>(operation: impl FnOnce(&Connection) -> T) -> Option<T> {
    let mut guard = DB.lock().ok()?;
    let conn = guard.current()?;
    let transaction = conn.unchecked_transaction().ok()?;
    let obsolete: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM archive_meta WHERE length(archive_id) = 64)
          OR EXISTS(SELECT 1 FROM archive_fts WHERE length(archive_id) = 64)",
            [],
            |row| row.get(0),
        )
        .ok()?;
    // Healthy Community queries remain read-only and can run alongside a WAL
    // writer. Purging is needed only for obsolete derived source-bound rows.
    if obsolete {
        transaction
            .execute("DELETE FROM archive_meta WHERE length(archive_id) = 64", [])
            .ok()?;
        transaction
            .execute("DELETE FROM archive_fts WHERE length(archive_id) = 64", [])
            .ok()?;
    }
    let result = operation(&transaction);
    transaction.commit().ok()?;
    Some(result)
}

fn search_connection(conn: &Connection, query: &str, limit: usize) -> Vec<FtsResult> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT archive_id, tool, command, snippet(archive_fts, 2, '»', '«', '…', 40), rank
         FROM archive_fts
         WHERE archive_fts MATCH ?1
          ORDER BY rank, archive_id
         LIMIT ?2",
    ) else {
        return Vec::new();
    };
    fts_rows(&mut stmt, params![query, limit as i64])
}

/// The persistent index restricted to the rows `partition` stored.
fn search_partition(
    conn: &Connection,
    query: &str,
    limit: usize,
    partition: &str,
) -> Vec<FtsResult> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT archive_fts.archive_id, archive_fts.tool, archive_fts.command,
                snippet(archive_fts, 2, '»', '«', '…', 40), rank
         FROM archive_fts
         JOIN archive_project ON archive_project.archive_id = archive_fts.archive_id
         WHERE archive_fts MATCH ?1 AND archive_project.project = ?3
          ORDER BY rank, archive_fts.archive_id
         LIMIT ?2",
    ) else {
        return Vec::new();
    };
    fts_rows(&mut stmt, params![query, limit as i64, partition])
}

fn fts_rows(stmt: &mut rusqlite::Statement<'_>, params: impl rusqlite::Params) -> Vec<FtsResult> {
    stmt.query_map(params, |row| {
        Ok(FtsResult {
            archive_id: row.get(0)?,
            tool: row.get(1)?,
            command: row.get(2)?,
            snippet: row.get(3)?,
            rank: row.get(4)?,
        })
    })
    .ok()
    .map(|rows| rows.flatten().collect::<Vec<_>>())
    .unwrap_or_default()
}

pub fn entry_count() -> usize {
    super::legacy_adoption::auto_adopt_archives();
    super::policy::runtime::with_source_view(entry_count_current).unwrap_or_default()
}

fn entry_count_current() -> usize {
    let bound = super::archive::admitted_entries(None).len();
    if super::policy::runtime::is_active() {
        return bound;
    }
    let Some(partition) = super::archive::current_partition() else {
        return bound;
    };
    bound
        + with_legacy_index(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM archive_meta
                 JOIN archive_project ON archive_project.archive_id = archive_meta.archive_id
                 WHERE archive_project.project = ?1",
                params![partition],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize
        })
        .unwrap_or(0)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    struct EnvGuard(Option<std::ffi::OsString>);

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(previous) = &self.0 {
                crate::test_env::set_var("LEAN_CTX_DATA_DIR", previous);
            } else {
                crate::test_env::remove_var("LEAN_CTX_DATA_DIR");
            }
        }
    }

    #[test]
    fn fts_roundtrip() {
        let _lock = crate::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let _env = EnvGuard(std::env::var_os("LEAN_CTX_DATA_DIR"));
        crate::test_env::set_var("LEAN_CTX_DATA_DIR", tmp.path());

        // Force re-open by directly testing open_db
        let conn = open_db().expect("should open");
        conn.execute(
            "INSERT INTO archive_meta (archive_id, tool, command, created_at) VALUES ('t1', 'shell', 'git log', '2026-01-01')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO archive_fts (archive_id, tool, command, content) VALUES ('t1', 'shell', 'git log', 'commit abc refactored the parser module')",
            [],
        ).unwrap();

        let mut stmt = conn
            .prepare("SELECT archive_id FROM archive_fts WHERE archive_fts MATCH 'parser'")
            .unwrap();
        let ids: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(ids, vec!["t1"]);
    }

    /// #2378: delete markers and the WAL copy of VACUUM counted as content, so
    /// going over the cap once emptied the whole archive.
    #[test]
    fn the_cap_removes_only_the_entries_that_do_not_fit() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let previous = std::env::var_os("LEAN_CTX_ARCHIVE_DB_MAX_MB");
        crate::test_env::set_var("LEAN_CTX_ARCHIVE_DB_MAX_MB", "1");
        let conn = open_db().expect("should open");
        let fill = |from: usize, to: usize| {
            for n in from..to {
                let id = format!("e{n:05}");
                let text: String = (0..160)
                    .map(|w| {
                        blake3::hash(format!("{n}-{w}").as_bytes()).to_hex()[..24].to_string() + " "
                    })
                    .collect();
                conn.execute(
                    "INSERT INTO archive_meta (archive_id, tool, command, created_at) VALUES (?1, 'shell', 'c', ?1)",
                    params![id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO archive_fts (archive_id, tool, command, content) VALUES (?1, 'shell', 'c', ?2)",
                    params![id, text],
                )
                .unwrap();
            }
        };
        let count = || -> i64 {
            conn.query_row("SELECT COUNT(*) FROM archive_meta", [], |row| row.get(0))
                .unwrap()
        };
        let cap = max_db_bytes();

        // Over the cap only through the WAL: nothing has to go.
        fill(0, 60);
        assert!(db_size_bytes() > cap && live_bytes(&conn).unwrap() < cap);
        enforce_cap_locked(&conn);
        let kept = count();
        let small = db_size_bytes();

        // Really over the cap: the oldest go, the newest stay.
        fill(60, 400);
        assert!(live_bytes(&conn).unwrap() > cap);
        enforce_cap_locked(&conn);
        let (left, size) = (count(), db_size_bytes());
        let newest: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM archive_meta WHERE archive_id = 'e00399'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        match previous {
            Some(value) => crate::test_env::set_var("LEAN_CTX_ARCHIVE_DB_MAX_MB", value),
            None => crate::test_env::remove_var("LEAN_CTX_ARCHIVE_DB_MAX_MB"),
        }
        assert_eq!(kept, 60);
        assert!(small <= cap, "{small}");
        assert!(left > 50 && left < 400 && newest == 1, "{left} left");
        assert!(size <= cap, "{size}");
    }

    /// AP05-G4: one index per installation served every project's archive
    /// snippets, ids, counts and listings, and any id resolved anywhere.
    #[test]
    fn archives_are_discovered_and_resolved_only_in_their_project() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
        crate::test_env::set_var("LEAN_CTX_ARCHIVE", "1");
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let in_project = |root: &std::path::Path, f: &dyn Fn()| {
            crate::core::policy::runtime::REQUEST_PROJECT
                .sync_scope(std::cell::RefCell::new(Some(root.to_path_buf())), f);
        };
        let content = "ap05g4 quartzmarker output line\n".repeat(64);
        let id = std::cell::RefCell::new(String::new());
        in_project(a.path(), &|| {
            *id.borrow_mut() = super::super::archive::store("ctx_shell", "make", &content, None)
                .expect("archived");
        });
        let id = id.into_inner();
        in_project(b.path(), &|| {
            assert!(search("quartzmarker", 10).is_empty());
            assert_eq!(entry_count(), 0);
            assert!(super::super::archive::list_entries(None).is_empty());
            assert!(super::super::archive::retrieve(&id).is_none());
            // The same text stored here is this project's own entry: none of
            // A's metadata (command, session, aliases) is shared (review S1).
            let own = super::super::archive::store("ctx_shell", "make b", &content, None)
                .expect("archived");
            assert_ne!(own, id);
            let listed = super::super::archive::list_entries(None);
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].command, "make b");
        });
        in_project(a.path(), &|| {
            assert_eq!(search("quartzmarker", 10)[0].archive_id, id);
            assert_eq!(entry_count(), 1);
            assert_eq!(super::super::archive::list_entries(None).len(), 1);
            assert_eq!(
                super::super::archive::retrieve(&id).as_deref(),
                Some(content.as_str())
            );
        });
        crate::test_env::remove_var("LEAN_CTX_ARCHIVE");
    }

    #[test]
    fn open_db_bounds_the_wal() {
        let _lock = crate::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let _env = EnvGuard(std::env::var_os("LEAN_CTX_DATA_DIR"));
        crate::test_env::set_var("LEAN_CTX_DATA_DIR", tmp.path());

        let conn = open_db().expect("should open");

        // WAL journal mode is required for the FTS write path.
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_lowercase(), "wal");

        // A bounded (non-zero) autocheckpoint is what keeps the sidecar from
        // growing unbounded when another process holds the DB open.
        let autocheckpoint: i64 = conn
            .query_row("PRAGMA wal_autocheckpoint;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(autocheckpoint, 1000);
    }

    #[test]
    fn cached_connection_tracks_the_active_data_dir() {
        let _lock = crate::core::data_dir::test_env_lock();
        let original_path = db_path();
        let _env = EnvGuard(std::env::var_os("LEAN_CTX_DATA_DIR"));
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();

        // Rows are served to the project that indexed them (AP05-G4).
        let project = first.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        crate::core::policy::runtime::REQUEST_PROJECT.sync_scope(
            std::cell::RefCell::new(Some(project)),
            || {
                crate::test_env::set_var("LEAN_CTX_DATA_DIR", first.path());
                index_entry(
                    "mes1609_first",
                    "ctx_shell",
                    "first",
                    "mes1609_fts_first_only",
                );
                assert_eq!(
                    search("mes1609_fts_first_only", 10)[0].archive_id,
                    "mes1609_first"
                );

                crate::test_env::set_var("LEAN_CTX_DATA_DIR", second.path());
                index_entry(
                    "mes1609_second",
                    "ctx_shell",
                    "second",
                    "mes1609_fts_second_only",
                );
                assert_eq!(
                    search("mes1609_fts_second_only", 10)[0].archive_id,
                    "mes1609_second"
                );
                assert!(search("mes1609_fts_first_only", 10).is_empty());

                crate::test_env::set_var(
                    "LEAN_CTX_DATA_DIR",
                    original_path.parent().unwrap().parent().unwrap(),
                );
                assert!(search("mes1609_fts_first_only", 10).is_empty());
                assert!(search("mes1609_fts_second_only", 10).is_empty());
            },
        );
    }
}
