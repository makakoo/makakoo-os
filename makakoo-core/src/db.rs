//! Rusqlite setup + idempotent schema migrations.
//!
//! Schemas are byte-reproduced from the Python source of truth so the
//! Rust rewrite and Python implementation can share the same acceptance
//! tests. Each table below has its Python source cited inline.
//!
//! Schema version lives in `PRAGMA user_version`. Wave 1 ships version 1:
//! the unified superset of every sqlite schema the user's install
//! currently runs. Later waves bump the version and layer ALTER TABLEs
//! for fields that don't exist yet.

use std::path::Path;

use rusqlite::Connection;

use crate::error::Result;

/// Current SQLite schema version persisted in `PRAGMA user_version`.
///
/// **Invariant:** `run_migrations` fast-paths whenever `user_version >= SCHEMA_VERSION`.
/// Any future table, column, index, or trigger addition MUST bump `SCHEMA_VERSION`
/// and add a corresponding `migrate_to_vN` step.
pub const SCHEMA_VERSION: i64 = 2;

/// Open a SQLite database in WAL mode with sensible defaults.
pub fn open_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    // Make the ordering test independent of rusqlite/SQLite build defaults.
    // Production immediately installs the explicit timeout below.
    #[cfg(test)]
    conn.busy_timeout(std::time::Duration::ZERO)?;
    // Several PRAGMAs (notably `journal_mode`, `busy_timeout`) return
    // the applied value as a result row. rusqlite's `execute_batch` and
    // `pragma_update` both reject row-returning statements, so we step
    // through them via `query` and drop the rows.
    for stmt in [
        "PRAGMA busy_timeout = 5000",
        "PRAGMA journal_mode = WAL",
        "PRAGMA synchronous = NORMAL",
        "PRAGMA foreign_keys = ON",
        "PRAGMA cache_size = -16384",
        "PRAGMA temp_store = MEMORY",
    ] {
        let mut s = conn.prepare(stmt)?;
        let mut rows = s.query([])?;
        // Drain any returned rows; don't care about the value.
        while rows.next()?.is_some() {}
    }
    Ok(conn)
}

/// Run idempotent migrations. Safe to call on every boot.
///
/// Fast-paths immediately when `PRAGMA user_version >= SCHEMA_VERSION`
/// (single integer read, zero DDL, zero full-table scans, zero write locks
/// on read-only CLI/MCP commands).
///
/// When an upgrade is required, wraps the entire schema transition — including
/// `SCHEMA_V1`, legacy drift healing, v2 column/dedup/index migration, and
/// `PRAGMA user_version` bump — inside one atomic `BEGIN IMMEDIATE` transaction
/// with double-checked version re-validation so concurrent cold-boot processes
/// never race on `ALTER TABLE` or hit `SQLITE_BUSY_SNAPSHOT`.
pub fn run_migrations(conn: &Connection) -> Result<()> {
    let current = schema_version(conn)?;
    if current >= SCHEMA_VERSION {
        if current > SCHEMA_VERSION {
            tracing::warn!(
                db_version = current,
                supported_version = SCHEMA_VERSION,
                "opening SQLite database with newer schema version than this binary"
            );
        }
        return Ok(());
    }

    conn.execute_batch("BEGIN IMMEDIATE")?;
    let res: Result<()> = (|| {
        // Double-check inside the write lock in case a concurrent process
        // finished migrating while we waited for BEGIN IMMEDIATE.
        if schema_version(conn)? >= SCHEMA_VERSION {
            return Ok(());
        }
        conn.execute_batch(SCHEMA_V1)?;
        heal_legacy_schema_drift(conn)?;
        migrate_to_v2(conn)?;
        // `PRAGMA user_version = N` is transactional in SQLite and a no-row
        // PRAGMA on most builds; drain rows for forward-compat with rusqlite.
        let sql = format!("PRAGMA user_version = {SCHEMA_VERSION}");
        let mut s = conn.prepare(&sql)?;
        let mut rows = s.query([])?;
        while rows.next()?.is_some() {}
        Ok(())
    })();

    match res {
        Ok(()) => {
            if let Err(e) = conn.execute_batch("COMMIT") {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e.into());
            }
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Converge Python-era schema drift so a migrated DB behaves identically
/// to a freshly-created one under `SCHEMA_V1`. Idempotent — safe to run
/// on every boot.
///
/// ## What it fixes
///
/// 1. **Legacy FTS5 triggers.** The Python implementation maintained
///    `brain_fts` / `brain_anchors_fts` with AFTER INSERT/UPDATE/DELETE
///    triggers on `brain_docs`. The Rust store mirrors FTS writes
///    directly in `write_document`, so the old triggers double-insert
///    the same rowid into the FTS shadow table and crash with
///    `PRIMARY KEY constraint failed` (SQLite 1555). Drop unconditionally.
///
/// 2. **NULL `content_hash` rows in `recall_stats`.** The live schema
///    declares `content_hash TEXT PRIMARY KEY`, but an earlier Python
///    pass wrote rows with NULL hashes before the constraint landed.
///    Rust `rusqlite` row deserialisation fails hard on NULL → `String`,
///    which breaks `MemoryPromoter::rank_candidates()` — surfaces as
///    `sqlite error: Invalid column type Null at index: 0` on every
///    sancho tick. These rows carry no promotable signal; delete them.
fn heal_legacy_schema_drift(conn: &Connection) -> Result<()> {
    for trig in [
        "brain_docs_ai",
        "brain_docs_ad",
        "brain_docs_au",
        "brain_docs_anchors_ai",
        "brain_docs_anchors_ad",
        "brain_docs_anchors_au",
    ] {
        conn.execute(&format!("DROP TRIGGER IF EXISTS {trig}"), [])?;
    }
    // NULL content_hash rows trip the Rust row deserialiser. Cheap to
    // delete — a NULL primary key row is un-joinable anyway.
    conn.execute("DELETE FROM recall_stats WHERE content_hash IS NULL", [])?;
    // Orphan brain_vectors rows — doc_id pointing to a brain_docs.id
    // that no longer exists (classic post-.recover artefact: vectors
    // were written for IDs that didn't survive the b-tree rebuild).
    // Under `PRAGMA foreign_keys=ON` this state is impossible going
    // forward, but older DBs may carry it. Clear it so vector-search
    // results can never reference a ghost doc_id.
    conn.execute(
        "DELETE FROM brain_vectors WHERE doc_id NOT IN (SELECT id FROM brain_docs)",
        [],
    )?;
    ensure_column(conn, "brain_docs", "source_name", "TEXT DEFAULT 'default'")?;
    ensure_column(conn, "brain_docs", "source_type", "TEXT DEFAULT 'logseq'")?;
    ensure_column(
        conn,
        "brain_docs",
        "source_role",
        "TEXT DEFAULT 'canonical'",
    )?;
    ensure_column(conn, "brain_docs", "relative_path", "TEXT")?;
    ensure_column(conn, "brain_vectors", "model", "TEXT DEFAULT 'unknown'")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_brain_vectors_model ON brain_vectors(model, dim)",
        [],
    )?;
    Ok(())
}

/// Schema v2 additions (called inside `run_migrations`'s `BEGIN IMMEDIATE` tx):
/// 1. `brain_docs.file_mtime_ns` and `brain_docs.file_size` for O(stat) sync fast-skip.
/// 2. Deduplicate any pre-existing duplicate `(src, dst, edge_type)` rows in
///    `brain_graph_edges` (summing weights into `MIN(id)` in a single linear pass
///    via a temp PK lookup table) and enforce uniqueness via
///    `idx_brain_graph_edges_triple` so edge upserts are O(log N) via `ON CONFLICT`.
fn migrate_to_v2(conn: &Connection) -> Result<()> {
    ensure_column(conn, "brain_docs", "file_mtime_ns", "INTEGER")?;
    ensure_column(conn, "brain_docs", "file_size", "INTEGER")?;

    let has_dups: bool = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM brain_graph_edges
                 GROUP BY src, dst, edge_type
                 HAVING COUNT(*) > 1
             )",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|v| v != 0)?;
    if has_dups {
        conn.execute_batch(
            "DROP TABLE IF EXISTS temp._v2_edge_keep;
             CREATE TEMP TABLE _v2_edge_keep (
                 keep_id INTEGER PRIMARY KEY,
                 total_weight REAL NOT NULL
             );
             INSERT INTO _v2_edge_keep (keep_id, total_weight)
                 SELECT MIN(id), SUM(weight)
                 FROM brain_graph_edges
                 GROUP BY src, dst, edge_type;
             UPDATE brain_graph_edges
                 SET weight = (
                     SELECT total_weight
                     FROM _v2_edge_keep
                     WHERE keep_id = brain_graph_edges.id
                 )
                 WHERE id IN (SELECT keep_id FROM _v2_edge_keep);
             DELETE FROM brain_graph_edges
                 WHERE id NOT IN (SELECT keep_id FROM _v2_edge_keep);
             DROP TABLE _v2_edge_keep;",
        )?;
    }
    conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_brain_graph_edges_triple
         ON brain_graph_edges(src, dst, edge_type)",
        [],
    )?;
    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, column: &str, definition: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|c| c == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
            [],
        )?;
    }
    Ok(())
}

/// Read the current schema version from `PRAGMA user_version`.
pub fn schema_version(conn: &Connection) -> Result<i64> {
    let v: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(v)
}

// ─────────────────────────────────────────────────────────────────────
// SCHEMA_V1 — superset reproducing the Python schemas verbatim.
// Sources:
//   brain_docs / brain_fts / brain_vectors / entity_graph / events /
//     cache / recall_log / recall_stats:
//       plugins-core/lib-harvey-core/src/core/superbrain/store.py:109-227
//   brain_anchors_fts:
//       plugins-core/lib-harvey-core/src/core/superbrain/migrations/001_add_anchor_columns.py:36
//   brain_anchor_vectors:
//       plugins-core/lib-harvey-core/src/core/superbrain/migrations/002_add_anchor_vectors.py:26
//   artifacts:
//       plugins-core/lib-harvey-core/src/core/orchestration/artifact_store.py:119
//   bus_events (persistent event bus; renamed to avoid clash with
//     superbrain.events):
//       plugins-core/lib-harvey-core/src/core/orchestration/persistent_event_bus.py:97
//   chat_messages / chat_sessions (renamed from messages/sessions to
//     avoid clash with brain tables):
//       plugins-core/lib-harvey-core/src/core/chat/store.py:28,41
//   chat_tasks (renamed from tasks):
//       plugins-core/lib-harvey-core/src/core/chat/task_queue.py:139
//   chat_cooldowns:
//       plugins-core/lib-harvey-core/src/core/chat/channels/cooldowns.py:50
//   agents:
//       plugins-core/lib-harvey-core/src/core/orchestration/agent_discovery/store.py:32
//
// IMPORTANT: table column names match the Python implementation exactly.
// Where a table name conflicts across Python modules (each module opens
// its own sqlite file, so "events" means different things in
// superbrain.store vs persistent_event_bus), we namespace here because
// makakoo-core targets a single unified DB file.
// ─────────────────────────────────────────────────────────────────────
const SCHEMA_V1: &str = r#"
-- ─── superbrain ───────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS brain_docs (
    id INTEGER PRIMARY KEY,
    path TEXT UNIQUE NOT NULL,
    name TEXT NOT NULL,
    doc_type TEXT NOT NULL,
    content TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    entities TEXT DEFAULT '[]',
    char_count INTEGER DEFAULT 0,
    source_name TEXT DEFAULT 'default',
    source_type TEXT DEFAULT 'logseq',
    source_role TEXT DEFAULT 'canonical',
    relative_path TEXT,
    file_mtime_ns INTEGER,
    file_size INTEGER,
    updated_at TEXT DEFAULT (datetime('now'))
);

CREATE VIRTUAL TABLE IF NOT EXISTS brain_fts USING fts5(
    name, content, entities,
    content=brain_docs,
    content_rowid=id,
    tokenize='porter unicode61'
);

-- FTS5 with content= automatically synchronizes the index on INSERT/UPDATE/DELETE.
-- No manual triggers needed. The old triggers used invalid syntax for FTS5 virtual tables.

CREATE TABLE IF NOT EXISTS brain_vectors (
    doc_id INTEGER PRIMARY KEY REFERENCES brain_docs(id),
    embedding BLOB NOT NULL,
    dim INTEGER NOT NULL,
    model TEXT DEFAULT 'unknown',
    created_at TEXT DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS brain_vector_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS brain_anchors_fts USING fts5(
    anchor, context, doc_path,
    tokenize='porter unicode61'
);

CREATE TABLE IF NOT EXISTS brain_anchor_vectors (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    anchor_hash TEXT NOT NULL,
    doc_id INTEGER,
    embedding BLOB NOT NULL,
    dim INTEGER NOT NULL,
    model TEXT NOT NULL,
    created_at TEXT DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_brain_anchor_vectors_model
    ON brain_anchor_vectors(model);
CREATE INDEX IF NOT EXISTS idx_brain_anchor_vectors_anchor_hash
    ON brain_anchor_vectors(anchor_hash);

CREATE TABLE IF NOT EXISTS entity_graph (
    id INTEGER PRIMARY KEY,
    subject TEXT NOT NULL,
    predicate TEXT NOT NULL,
    object TEXT NOT NULL,
    valid_from TEXT,
    valid_to TEXT,
    confidence REAL DEFAULT 1.0,
    source TEXT,
    created_at TEXT DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS eg_subject ON entity_graph(subject);
CREATE INDEX IF NOT EXISTS eg_object ON entity_graph(object);

-- ─── superbrain_events ──────────────────────────────────────────────
-- T18 — schema drift fix. Originally this table was called `events`, a
-- direct port of Python's `core/superbrain/store.py` events table. But
-- the user's live `data/events.db` (written by the Python
-- PersistentEventBus at `core/orchestration/persistent_event_bus.py`) ALSO
-- has a table called `events`, with a completely different shape:
-- `(seq, topic, source, data, timestamp)`. When Rust runs migrations
-- against a pre-existing events.db, `CREATE TABLE IF NOT EXISTS events`
-- sees the legacy table and skips, then
-- `CREATE INDEX ... ON events(event_type, ...)` crashes with
-- "no such column: event_type". That's the "swarm subsystem unavailable"
-- error reported by `makakoo-mcp --health`.
--
-- Fix: rename the Rust-side table to `superbrain_events` so it can never
-- collide with the legacy Python PersistentEventBus table name. The
-- `bus_events` table (Rust PersistentEventBus canonical) is already
-- collision-free. Historical events from the legacy file remain
-- reachable only through the Python reader — migrating them is deferred
-- to a dedicated sprint.
CREATE TABLE IF NOT EXISTS superbrain_events (
    id INTEGER PRIMARY KEY,
    event_type TEXT NOT NULL,
    agent TEXT NOT NULL,
    summary TEXT NOT NULL,
    details TEXT DEFAULT '{}',
    occurred_at TEXT DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_superbrain_events_type
    ON superbrain_events(event_type, occurred_at);

CREATE TABLE IF NOT EXISTS cache (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    expires_at TEXT
);

CREATE TABLE IF NOT EXISTS recall_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    doc_id INTEGER NOT NULL,
    doc_path TEXT NOT NULL DEFAULT '',
    content_hash TEXT NOT NULL,
    query_hash TEXT NOT NULL,
    score REAL NOT NULL DEFAULT 0.0,
    source TEXT NOT NULL DEFAULT 'search',
    recalled_at TEXT NOT NULL DEFAULT (datetime('now')),
    recall_day TEXT NOT NULL DEFAULT (date('now'))
);
CREATE INDEX IF NOT EXISTS idx_recall_doc_id ON recall_log(doc_id);
CREATE INDEX IF NOT EXISTS idx_recall_content_hash ON recall_log(content_hash);
CREATE INDEX IF NOT EXISTS idx_recall_day ON recall_log(recall_day);
CREATE INDEX IF NOT EXISTS idx_recall_query_hash ON recall_log(query_hash);

CREATE TABLE IF NOT EXISTS recall_stats (
    content_hash TEXT PRIMARY KEY,
    doc_id INTEGER NOT NULL,
    doc_path TEXT NOT NULL DEFAULT '',
    snippet TEXT DEFAULT '',
    recall_count INTEGER DEFAULT 0,
    unique_queries INTEGER DEFAULT 0,
    unique_days INTEGER DEFAULT 0,
    total_score REAL DEFAULT 0.0,
    max_score REAL DEFAULT 0.0,
    first_recalled_at TEXT,
    last_recalled_at TEXT,
    consolidation_hits INTEGER DEFAULT 0,
    promoted_at TEXT,
    concept_tags TEXT DEFAULT '[]'
);

-- ─── memory promotions (wave 2 fills behaviour; table lives here) ──
CREATE TABLE IF NOT EXISTS memory_promotions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content_hash TEXT NOT NULL,
    doc_id INTEGER,
    doc_path TEXT NOT NULL DEFAULT '',
    promoted_at TEXT NOT NULL DEFAULT (datetime('now')),
    reason TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_memory_promotions_content_hash
    ON memory_promotions(content_hash);

-- ─── orchestration ────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS artifacts (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    producer        TEXT NOT NULL,
    payload         TEXT NOT NULL,
    depends_on      TEXT NOT NULL DEFAULT '[]',
    created_at      REAL NOT NULL,
    ttl_seconds     INTEGER NOT NULL DEFAULT 86400,
    version         INTEGER NOT NULL DEFAULT 1,
    pinned          INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_artifacts_name
    ON artifacts(name, version DESC);
CREATE INDEX IF NOT EXISTS idx_artifacts_producer
    ON artifacts(producer);
CREATE INDEX IF NOT EXISTS idx_artifacts_created
    ON artifacts(created_at);

CREATE TABLE IF NOT EXISTS bus_events (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    topic       TEXT NOT NULL,
    source      TEXT NOT NULL DEFAULT '',
    data        TEXT NOT NULL,
    timestamp   REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_bus_events_topic
    ON bus_events(topic, seq);
CREATE INDEX IF NOT EXISTS idx_bus_events_timestamp
    ON bus_events(timestamp);

CREATE TABLE IF NOT EXISTS agents (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    status          TEXT NOT NULL,
    lease_expires_at REAL,
    metadata        TEXT NOT NULL DEFAULT '{}',
    registered_at   REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_lease ON agents(lease_expires_at);

-- ─── chat ─────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS chat_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel TEXT NOT NULL,
    channel_user_id TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    metadata TEXT DEFAULT '{}',
    created_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_chat_messages_channel_user
    ON chat_messages(channel, channel_user_id, created_at);

CREATE TABLE IF NOT EXISTS chat_sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel TEXT NOT NULL,
    channel_user_id TEXT NOT NULL,
    started_at REAL NOT NULL,
    last_active REAL NOT NULL,
    message_count INTEGER DEFAULT 0,
    metadata TEXT DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_chat_sessions_channel_user
    ON chat_sessions(channel, channel_user_id);

CREATE TABLE IF NOT EXISTS chat_tasks (
    id TEXT PRIMARY KEY,
    channel TEXT NOT NULL,
    user_id TEXT NOT NULL,
    goal TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at REAL NOT NULL,
    started_at REAL,
    completed_at REAL,
    context TEXT DEFAULT '{}',
    messages TEXT DEFAULT '[]',
    current_goal TEXT DEFAULT '',
    awaiting_input_prompt TEXT DEFAULT '',
    progress_messages TEXT DEFAULT '[]',
    result TEXT DEFAULT '',
    files_to_send TEXT DEFAULT '[]',
    error TEXT DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_chat_tasks_user_active
    ON chat_tasks(channel, user_id, state);
CREATE INDEX IF NOT EXISTS idx_chat_tasks_created
    ON chat_tasks(created_at);

CREATE TABLE IF NOT EXISTS chat_cooldowns (
    channel TEXT NOT NULL,
    channel_user_id TEXT NOT NULL,
    expires_at REAL NOT NULL,
    reason TEXT DEFAULT '',
    PRIMARY KEY (channel, channel_user_id)
);
CREATE INDEX IF NOT EXISTS idx_chat_cooldowns_expires
    ON chat_cooldowns(expires_at);

-- ─── costs (T11 — CostTracker canonical schema) ───────────────────
-- Source of truth for the Rust `telemetry::costs::CostTracker`. Python's
-- `core/telemetry/cost_tracker.py` writes to a JSONL file — the Rust
-- port is authoritative for the sqlite shape. Columns mirror the Rust
-- `CostRecord` struct one-to-one.
CREATE TABLE IF NOT EXISTS costs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    occurred_at TEXT NOT NULL,
    agent TEXT NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    prompt_tokens INTEGER NOT NULL DEFAULT 0,
    completion_tokens INTEGER NOT NULL DEFAULT 0,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    usd REAL NOT NULL DEFAULT 0.0,
    metadata_json TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_costs_occurred_at ON costs(occurred_at);
CREATE INDEX IF NOT EXISTS idx_costs_agent ON costs(agent);
CREATE INDEX IF NOT EXISTS idx_costs_model ON costs(model);

-- ─── outbound drafts (T11 — human-in-the-loop approval queue) ─────
-- Draft buffer for emails/LinkedIn/telegram. HARD RULE: status starts
-- as 'pending' and must pass through 'approved' before 'sent'. No
-- auto-send path exists in the Rust API — the OutboundQueue intentionally
-- does not expose a send() method. Channel adapters live elsewhere and
-- only accept drafts whose status is already 'approved'.
CREATE TABLE IF NOT EXISTS outbound_drafts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel TEXT NOT NULL,
    recipient TEXT NOT NULL,
    subject TEXT,
    body TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    created_at TEXT NOT NULL,
    approved_at TEXT,
    sent_at TEXT,
    reject_reason TEXT
);
CREATE INDEX IF NOT EXISTS idx_outbound_status
    ON outbound_drafts(status, created_at);
CREATE INDEX IF NOT EXISTS idx_outbound_channel
    ON outbound_drafts(channel, created_at);

-- ─── swarm (Tier-C subsystem — T15) ──────────────────────────────
-- Typed artifact log scoped to swarm runs. Separate from the legacy
-- `artifacts` table above (which is the name-versioned Phase 1.5 KV
-- store and is shaped very differently). Every row here carries a
-- `run_id` so a dispatcher can fetch the full trace of one dispatch.
CREATE TABLE IF NOT EXISTS swarm_artifacts (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    kind          TEXT NOT NULL,
    run_id        TEXT NOT NULL,
    parent_id     INTEGER,
    agent         TEXT NOT NULL,
    content       TEXT NOT NULL,
    metadata_json TEXT,
    created_at    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_swarm_artifacts_run
    ON swarm_artifacts(run_id);
CREATE INDEX IF NOT EXISTS idx_swarm_artifacts_kind
    ON swarm_artifacts(kind, id DESC);

-- ─── graph nodes/edges (wave 2 populates) ────────────────────────
CREATE TABLE IF NOT EXISTS brain_graph_nodes (
    id TEXT PRIMARY KEY,
    label TEXT NOT NULL,
    node_type TEXT NOT NULL DEFAULT 'entity',
    degree INTEGER NOT NULL DEFAULT 0,
    metadata TEXT DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS brain_graph_edges (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    src TEXT NOT NULL,
    dst TEXT NOT NULL,
    edge_type TEXT NOT NULL DEFAULT 'mentions',
    weight REAL NOT NULL DEFAULT 1.0,
    metadata TEXT DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_brain_graph_edges_src
    ON brain_graph_edges(src);
CREATE INDEX IF NOT EXISTS idx_brain_graph_edges_dst
    ON brain_graph_edges(dst);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let conn = open_db(&path).unwrap();
        (dir, conn)
    }

    #[test]
    fn open_db_applies_wal_pragma() {
        let (_dir, conn) = tmp_db();
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn open_db_waits_for_fresh_db_write_lock_before_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pragma-order.db");
        let locker = Connection::open(&path).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let thread_path = path.clone();
        let handle = std::thread::spawn(move || open_db(&thread_path));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            !handle.is_finished(),
            "WAL activation returned SQLITE_BUSY before busy_timeout was installed"
        );
        locker.execute_batch("COMMIT").unwrap();
        let conn = handle.join().unwrap().unwrap();
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn run_migrations_sets_user_version() {
        let (_dir, conn) = tmp_db();
        run_migrations(&conn).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn run_migrations_is_idempotent() {
        let (_dir, conn) = tmp_db();
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn every_expected_table_exists() {
        let (_dir, conn) = tmp_db();
        run_migrations(&conn).unwrap();

        let tables = [
            "brain_docs",
            "brain_fts",
            "brain_vectors",
            "brain_vector_meta",
            "brain_anchors_fts",
            "brain_anchor_vectors",
            "entity_graph",
            "superbrain_events",
            "cache",
            "recall_log",
            "recall_stats",
            "memory_promotions",
            "artifacts",
            "bus_events",
            "agents",
            "chat_messages",
            "chat_sessions",
            "chat_tasks",
            "chat_cooldowns",
            "costs",
            "outbound_drafts",
            "swarm_artifacts",
            "brain_graph_nodes",
            "brain_graph_edges",
        ];
        for t in tables {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                    [t],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "table {t} missing after migrations");
        }
    }

    /// T18 regression — the user's live `data/events.db` has a legacy
    /// `events` table with the Python PersistentEventBus shape
    /// `(seq, topic, source, data, timestamp)`. Running migrations over
    /// that file used to fail with "no such column: event_type" because
    /// the old `events_type` index tried to reference `event_type` on
    /// the legacy table. After the rename to `superbrain_events`,
    /// migrations must succeed over a pre-existing legacy events DB and
    /// the `bus_events` table must also be queryable (T12 PersistentEventBus
    /// health check).
    #[test]
    fn migrations_survive_legacy_python_events_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.db");
        // Pre-seed the legacy Python shape.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE events (
                    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
                    topic       TEXT NOT NULL,
                    source      TEXT NOT NULL DEFAULT '',
                    data        TEXT NOT NULL,
                    timestamp   REAL NOT NULL
                );
                CREATE INDEX idx_events_topic ON events(topic, seq);
                INSERT INTO events (topic, source, data, timestamp)
                    VALUES ('sancho.tick', 'test', '{}', 1775000000.0);
                "#,
            )
            .unwrap();
        }
        // Now run Rust migrations over it — must not crash.
        let conn = open_db(&path).unwrap();
        run_migrations(&conn).unwrap();
        // Rust-side bus_events + superbrain_events must both exist now.
        for t in ["bus_events", "superbrain_events"] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                    [t],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "{t} must exist after migrations");
        }
        // Legacy events table still present and untouched — we did not
        // drop or alter it. Historical rows remain readable.
        let legacy_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(legacy_count, 1);
    }

    #[test]
    fn legacy_fts_triggers_get_dropped_by_migration() {
        // A DB carrying the Python-era brain_docs_ai/ad/au + _anchors_*
        // triggers must come out of run_migrations with all 6 gone.
        let (_dir, path) = tmp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE brain_docs (
                    id INTEGER PRIMARY KEY,
                    path TEXT UNIQUE NOT NULL,
                    name TEXT NOT NULL,
                    doc_type TEXT NOT NULL,
                    content TEXT NOT NULL,
                    content_hash TEXT NOT NULL,
                    entities TEXT DEFAULT '[]',
                    char_count INTEGER DEFAULT 0,
                    updated_at TEXT DEFAULT (datetime('now')),
                    anchor TEXT,
                    anchor_keywords TEXT,
                    anchor_entities TEXT
                 );
                 CREATE VIRTUAL TABLE brain_fts USING fts5(
                    name, content, entities,
                    content=brain_docs, content_rowid=id,
                    tokenize='porter unicode61');
                 CREATE VIRTUAL TABLE brain_anchors_fts USING fts5(
                    anchor, anchor_keywords, anchor_entities,
                    content='brain_docs', content_rowid='id',
                    tokenize='porter unicode61');
                 CREATE TRIGGER brain_docs_ai AFTER INSERT ON brain_docs BEGIN
                    INSERT INTO brain_fts(rowid, name, content, entities)
                    VALUES (new.id, new.name, new.content, new.entities);
                 END;
                 CREATE TRIGGER brain_docs_ad AFTER DELETE ON brain_docs BEGIN
                    INSERT INTO brain_fts(brain_fts, rowid, name, content, entities)
                    VALUES ('delete', old.id, old.name, old.content, old.entities);
                 END;
                 CREATE TRIGGER brain_docs_au AFTER UPDATE ON brain_docs BEGIN
                    INSERT INTO brain_fts(brain_fts, rowid, name, content, entities)
                    VALUES ('delete', old.id, old.name, old.content, old.entities);
                    INSERT INTO brain_fts(rowid, name, content, entities)
                    VALUES (new.id, new.name, new.content, new.entities);
                 END;
                 CREATE TRIGGER brain_docs_anchors_ai AFTER INSERT ON brain_docs BEGIN
                    INSERT INTO brain_anchors_fts(rowid, anchor, anchor_keywords, anchor_entities)
                    VALUES (new.id, new.anchor, new.anchor_keywords, new.anchor_entities);
                 END;
                 CREATE TRIGGER brain_docs_anchors_ad AFTER DELETE ON brain_docs BEGIN
                    INSERT INTO brain_anchors_fts(brain_anchors_fts, rowid, anchor, anchor_keywords, anchor_entities)
                    VALUES ('delete', old.id, old.anchor, old.anchor_keywords, old.anchor_entities);
                 END;
                 CREATE TRIGGER brain_docs_anchors_au AFTER UPDATE ON brain_docs BEGIN
                    INSERT INTO brain_anchors_fts(brain_anchors_fts, rowid, anchor, anchor_keywords, anchor_entities)
                    VALUES ('delete', old.id, old.anchor, old.anchor_keywords, old.anchor_entities);
                    INSERT INTO brain_anchors_fts(rowid, anchor, anchor_keywords, anchor_entities)
                    VALUES (new.id, new.anchor, new.anchor_keywords, new.anchor_entities);
                 END;",
            )
            .unwrap();
            let before: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name LIKE 'brain_docs_%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(before, 6, "fixture should pre-seed the 6 legacy triggers");
        }
        // Rust migration over the legacy fixture must drop every trigger.
        let conn = open_db(&path).unwrap();
        run_migrations(&conn).unwrap();
        let after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name LIKE 'brain_docs_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            after, 0,
            "all legacy triggers must be dropped by run_migrations"
        );
    }

    fn tmp_db_path() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        (dir, path)
    }

    #[test]
    fn heal_clears_null_content_hash_and_orphan_vectors() {
        // Seed a migrated DB with two flavours of legacy garbage and
        // prove run_migrations cleans both. The fixture has to bypass
        // `PRAGMA foreign_keys = ON` to insert the orphan in the first
        // place — which mirrors how the live DB acquired its 945
        // orphans (from a pre-FK Python era).
        let (_dir, conn) = tmp_db();
        run_migrations(&conn).unwrap();
        // Disable FK enforcement via pragma_update (execute_batch
        // rejects the row that PRAGMA returns).
        conn.pragma_update(None, "foreign_keys", false).unwrap();
        // Legitimate doc (rowid 1) that will have a vector.
        conn.execute(
            "INSERT INTO brain_docs (path, name, doc_type, content, content_hash)
             VALUES ('/tmp/real.md', 'real', 'page', 'body', 'h-real')",
            [],
        )
        .unwrap();
        // Two vectors: one keyed to the real doc, one orphan.
        conn.execute(
            "INSERT INTO brain_vectors (doc_id, embedding, dim, model)
             VALUES (1, x'00000000', 1, 'test')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO brain_vectors (doc_id, embedding, dim, model)
             VALUES (999, x'00000000', 1, 'orphan')",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        // Insert a NULL content_hash row into recall_stats via a trick —
        // the column is declared PRIMARY KEY but SQLite allows NULL in
        // non-INTEGER PK columns historically, so the upsert ladder from
        // Python can land them.
        conn.execute(
            "INSERT INTO recall_stats (content_hash, doc_id, doc_path)
             VALUES (NULL, 1, '/tmp/real.md')",
            [],
        )
        .ok(); // ignore if constraint actually fires in newer SQLite
        let orphans_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM brain_vectors WHERE doc_id NOT IN (SELECT id FROM brain_docs)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // Simulate a legacy pre-v2 DB upgrading through run_migrations.
        conn.pragma_update(None, "user_version", 1i64).unwrap();
        run_migrations(&conn).unwrap();
        let orphans_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM brain_vectors WHERE doc_id NOT IN (SELECT id FROM brain_docs)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let null_hashes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recall_stats WHERE content_hash IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            orphans_before >= 1,
            "fixture must seed at least 1 orphan vector"
        );
        assert_eq!(orphans_after, 0, "heal must clear orphan vectors");
        assert_eq!(null_hashes, 0, "heal must clear NULL content_hash rows");
    }

    #[test]
    fn run_migrations_fast_path_takes_zero_write_lock_on_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2.db");
        {
            let conn = open_db(&path).unwrap();
            run_migrations(&conn).unwrap();
            assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
        }
        // Opening strictly read-only proves the v2 fast-path issues zero
        // DDL, zero DELETE scans, and zero PRAGMA writes.
        let ro =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        run_migrations(&ro).unwrap();
        assert_eq!(schema_version(&ro).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn v1_to_v2_deduplicates_graph_edges_and_adds_file_stat_columns() {
        let (_dir, path) = tmp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            // Simulate a v1 DB: brain_docs without file_mtime_ns / file_size
            // and brain_graph_edges with duplicate (src, dst, edge_type) rows.
            conn.execute_batch(
                "CREATE TABLE brain_docs (
                    id INTEGER PRIMARY KEY,
                    path TEXT UNIQUE NOT NULL,
                    name TEXT NOT NULL,
                    doc_type TEXT NOT NULL,
                    content TEXT NOT NULL,
                    content_hash TEXT NOT NULL,
                    entities TEXT DEFAULT '[]',
                    char_count INTEGER DEFAULT 0,
                    updated_at TEXT DEFAULT (datetime('now'))
                 );
                 CREATE TABLE brain_graph_edges (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    src TEXT NOT NULL,
                    dst TEXT NOT NULL,
                    edge_type TEXT NOT NULL DEFAULT 'mentions',
                    weight REAL NOT NULL DEFAULT 1.0,
                    metadata TEXT DEFAULT '{}'
                 );
                 INSERT INTO brain_graph_edges (src, dst, edge_type, weight)
                     VALUES ('A', 'B', 'mentions', 2.0),
                            ('A', 'B', 'mentions', 3.5),
                            ('A', 'C', 'mentions', 1.0);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }

        let conn = open_db(&path).unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);

        // Duplicates must collapse into one row with summed weight.
        let edge_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM brain_graph_edges", [], |r| r.get(0))
            .unwrap();
        assert_eq!(edge_count, 2);
        let ab_weight: f64 = conn
            .query_row(
                "SELECT weight FROM brain_graph_edges WHERE src = 'A' AND dst = 'B' AND edge_type = 'mentions'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!((ab_weight - 5.5).abs() < 1e-9);

        // Unique index must reject duplicate (src, dst, edge_type) inserts.
        let dup_err = conn.execute(
            "INSERT INTO brain_graph_edges (src, dst, edge_type, weight) VALUES ('A', 'B', 'mentions', 1.0)",
            [],
        );
        assert!(
            dup_err.is_err(),
            "unique index idx_brain_graph_edges_triple must reject duplicate triples"
        );

        // New file stat columns must exist on brain_docs.
        let mut stmt = conn.prepare("PRAGMA table_info(brain_docs)").unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(cols.iter().any(|c| c == "file_mtime_ns"));
        assert!(cols.iter().any(|c| c == "file_size"));
    }

    #[test]
    fn concurrent_v1_to_v2_migrations_succeed_without_race_errors() {
        let (_dir, path) = tmp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE brain_docs (
                    id INTEGER PRIMARY KEY,
                    path TEXT UNIQUE NOT NULL,
                    name TEXT NOT NULL,
                    doc_type TEXT NOT NULL,
                    content TEXT NOT NULL,
                    content_hash TEXT NOT NULL,
                    entities TEXT DEFAULT '[]',
                    char_count INTEGER DEFAULT 0,
                    updated_at TEXT DEFAULT (datetime('now'))
                 );
                 CREATE TABLE brain_graph_edges (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    src TEXT NOT NULL,
                    dst TEXT NOT NULL,
                    edge_type TEXT NOT NULL DEFAULT 'mentions',
                    weight REAL NOT NULL DEFAULT 1.0,
                    metadata TEXT DEFAULT '{}'
                 );
                 INSERT INTO brain_graph_edges (src, dst, edge_type, weight)
                     VALUES ('X', 'Y', 'mentions', 1.0),
                            ('X', 'Y', 'mentions', 2.0);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }

        // Open every connection before any thread waits on the barrier: a
        // failed open inside a thread would panic before `wait()` and leave
        // the other threads blocked forever (hung CI for 50+ minutes).
        let conns: Vec<_> = (0..4).map(|_| open_db(&path).unwrap()).collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = conns
            .into_iter()
            .map(|conn| {
                let b = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    b.wait();
                    run_migrations(&conn).unwrap();
                    assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
                })
            })
            .collect();
        for h in handles {
            h.join().expect("concurrent migration thread panicked");
        }

        let conn = open_db(&path).unwrap();
        let weight: f64 = conn
            .query_row(
                "SELECT weight FROM brain_graph_edges WHERE src = 'X' AND dst = 'Y'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!((weight - 3.0).abs() < 1e-9);
    }
}
