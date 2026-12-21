//! SuperbrainStore — port of `core/superbrain/store.py` to Rust.
//!
//! # Schema mapping
//!
//! The Python source of truth uses a `brain_docs` table whose unique key
//! is `path TEXT UNIQUE NOT NULL` — NOT an integer rowid the caller
//! picks. To keep the public Rust API ergonomic (and to match the
//! task-spec signature `write_document(doc_id: &str, ...)`), we map the
//! caller-supplied `doc_id` onto the `path` column. Every helper here
//! speaks that mapping consistently.
//!
//! Metadata is serialized into the `entities` TEXT column as JSON. When
//! metadata is a JSON array of strings, it goes in verbatim (matching
//! the Python wikilink extraction format `["Harvey", "Makakoo OS"]`).
//! When metadata is any other shape, wikilinks are auto-extracted from
//! the content body so downstream entity-graph rebuilds keep working.
//!
//! # Behaviour locked in from the T1 Python oracle
//!
//! 1. **BM25 sign flip.** FTS5's `bm25()` returns negative scores
//!    (lower = better). Python flips the sign on emission so callers see
//!    higher-is-better scores. We do the same.
//! 2. **Journal recency boost.** After the flip, rows with
//!    `doc_type = 'journal'` receive a multiplicative boost keyed on the
//!    journal's date stem (`YYYY_MM_DD` → `YYYY-MM-DD`). Temporal-query
//!    boosts are stronger than the baseline boost. The multipliers match
//!    `store.py::search()` lines 729–754 verbatim.
//! 3. **Cosine dim guard.** A mismatched length returns `0.0` — the row
//!    is excluded rather than ranked on truncated dimensions.
//! 4. **Vector floor.** Any similarity `<= 0.3` is dropped from
//!    `vector_search` results. (Python uses `> 0.3`; we use strict
//!    greater-than to match.)
//! 5. **LE f32 blobs.** `f32::to_le_bytes()` + `f32::from_le_bytes()` so
//!    `b"\x00\x00\x80\x3f" == 1.0_f32`.
//! 6. **FTS5 tokenizer.** `porter unicode61` (set in `db::SCHEMA_V1`) —
//!    accent-folding ON.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::{open_db, run_migrations};
use crate::error::{MakakooError, Result};

/// Cache key toggled to `'1'` inside `write_document` / `delete_document`
/// transactions and reset to `'0'` atomically when `IngestEngine` finishes
/// rebuilding `entity_graph` + `brain_graph_{nodes,edges}`.
pub(crate) const GRAPH_DIRTY_CACHE_KEY: &str = "superbrain:graph_dirty";

// ─────────────────────────────────────────────────────────────────────
// Public types
// ─────────────────────────────────────────────────────────────────────

/// A ranked full-text search hit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    /// The document's stable identifier (maps to the `path` column).
    pub doc_id: String,
    pub content: String,
    pub doc_type: String,
    /// Higher = better. BM25 sign has already been flipped.
    pub score: f32,
    /// Deserialised entities/metadata JSON.
    pub metadata: Value,
    /// Source registry label, e.g. `default` or `personal`.
    pub source_name: String,
    /// Source adapter type, e.g. `logseq`, `obsidian`, `plain`, `auto-memory`.
    pub source_type: String,
    /// `canonical` for `$MAKAKOO_HOME/data/Brain`, `enrichment` for extras.
    pub source_role: String,
    /// Path relative to the source root when known.
    pub relative_path: Option<String>,
}

/// A ranked vector-similarity hit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VectorHit {
    pub doc_id: String,
    pub similarity: f32,
    pub content: String,
}

/// A raw document fetched by id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    pub doc_id: String,
    pub content: String,
    pub doc_type: String,
    pub created_at: DateTime<Utc>,
    pub metadata: Value,
    pub source_name: String,
    pub source_type: String,
    pub source_role: String,
    pub relative_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SourceMetadata {
    pub source_name: String,
    pub source_type: String,
    pub source_role: String,
    pub relative_path: Option<String>,
}

impl SourceMetadata {
    pub fn canonical(relative_path: Option<String>) -> Self {
        Self {
            source_name: "default".to_string(),
            source_type: "logseq".to_string(),
            source_role: "canonical".to_string(),
            relative_path,
        }
    }
}

/// Aggregate stats for observability.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreStats {
    pub doc_count: usize,
    pub vector_count: usize,
    pub size_bytes: u64,
}

// ─────────────────────────────────────────────────────────────────────
// Vector serialisation — little-endian f32 blobs
// ─────────────────────────────────────────────────────────────────────

/// Pack a slice of `f32` into a little-endian byte vector.
///
/// Matches Python's `struct.pack(f"{n}f", *vec)` byte layout, which is
/// native byte order on every platform we target (x86_64, aarch64) but
/// we enforce little-endian explicitly so cross-architecture dumps
/// round-trip.
pub fn pack_vector(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for v in vec {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Unpack a little-endian f32 blob. Non-multiple-of-4 lengths are
/// truncated (matching Python's `len(blob) // 4` behaviour).
pub fn unpack_vector(blob: &[u8]) -> Vec<f32> {
    let n = blob.len() / 4;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let start = i * 4;
        let bytes = [
            blob[start],
            blob[start + 1],
            blob[start + 2],
            blob[start + 3],
        ];
        out.push(f32::from_le_bytes(bytes));
    }
    out
}

/// Compute the Euclidean (L2) norm of a vector once before scanning candidates.
#[inline]
pub fn vector_norm(v: &[f32]) -> f32 {
    let mut sum: f32 = 0.0;
    for &x in v {
        sum += x * x;
    }
    sum.sqrt()
}

/// Zero-allocation cosine similarity directly between a query slice (with
/// precomputed L2 norm) and a packed little-endian `f32` byte blob.
///
/// Uses 4 independent accumulator lanes so LLVM can auto-vectorize under
/// strict IEEE-754 (NEON on aarch64, SSE2 on x86_64). Matches
/// `cosine_similarity(query, &unpack_vector(blob))` semantics: trailing
/// non-multiple-of-4 bytes are ignored (`blob.len() / 4`), mismatched
/// dimensions return `0.0`, zero-norm inputs return `0.0`, and any
/// non-finite (`NaN`/`Inf`) result returns `0.0` so corrupt vectors cannot
/// destabilize ranking.
#[inline]
pub fn cosine_similarity_le_bytes(query: &[f32], query_norm: f32, blob: &[u8]) -> f32 {
    if !query_norm.is_finite() || query_norm == 0.0 || blob.len() / 4 != query.len() {
        return 0.0;
    }
    let mut dot0: f32 = 0.0;
    let mut dot1: f32 = 0.0;
    let mut dot2: f32 = 0.0;
    let mut dot3: f32 = 0.0;
    let mut nb0: f32 = 0.0;
    let mut nb1: f32 = 0.0;
    let mut nb2: f32 = 0.0;
    let mut nb3: f32 = 0.0;

    let q_chunks = query.chunks_exact(4);
    let q_rem = q_chunks.remainder();
    let b_chunks = blob.chunks_exact(16);
    let b_rem = b_chunks.remainder();

    for (q4, b16) in q_chunks.zip(b_chunks) {
        let b0 = f32::from_le_bytes([b16[0], b16[1], b16[2], b16[3]]);
        let b1 = f32::from_le_bytes([b16[4], b16[5], b16[6], b16[7]]);
        let b2 = f32::from_le_bytes([b16[8], b16[9], b16[10], b16[11]]);
        let b3 = f32::from_le_bytes([b16[12], b16[13], b16[14], b16[15]]);
        dot0 += q4[0] * b0;
        dot1 += q4[1] * b1;
        dot2 += q4[2] * b2;
        dot3 += q4[3] * b3;
        nb0 += b0 * b0;
        nb1 += b1 * b1;
        nb2 += b2 * b2;
        nb3 += b3 * b3;
    }
    let mut dot = (dot0 + dot1) + (dot2 + dot3);
    let mut norm_b = (nb0 + nb1) + (nb2 + nb3);
    for (&q, chunk) in q_rem.iter().zip(b_rem.chunks_exact(4)) {
        let b = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        dot += q * b;
        norm_b += b * b;
    }
    if !norm_b.is_finite() || norm_b == 0.0 {
        return 0.0;
    }
    let sim = dot / (query_norm * norm_b.sqrt());
    if sim.is_finite() {
        sim
    } else {
        0.0
    }
}

/// Fetch `(path, content)` from `brain_docs` only for the top `limit` scored
/// `(doc_id, similarity)` pairs, preserving descending similarity order.
///
/// Uses O(N) partial selection (`select_nth_unstable_by`) so only the top
/// `limit` candidates are sorted in O(k log k). Falls back to the remaining
/// tail only in the rare case an orphaned vector points to a deleted doc.
pub(crate) fn fetch_top_vector_hits(
    conn: &Connection,
    mut scored: Vec<(i64, f32)>,
    limit: usize,
) -> Result<Vec<VectorHit>> {
    scored.retain(|(_, sim)| sim.is_finite());
    if scored.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let cmp_desc = |a: &(i64, f32), b: &(i64, f32)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0));
    let head_len = limit.min(scored.len());
    if scored.len() > limit {
        scored.select_nth_unstable_by(limit, cmp_desc);
        scored[..limit].sort_by(cmp_desc);
    } else {
        scored.sort_by(cmp_desc);
    }
    let mut out = Vec::with_capacity(head_len);
    let mut doc_stmt = conn.prepare("SELECT path, content FROM brain_docs WHERE id = ?1")?;
    for &(doc_id, similarity) in &scored[..head_len] {
        if let Some((path, content)) = doc_stmt
            .query_row(params![doc_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        {
            out.push(VectorHit {
                doc_id: path,
                similarity,
                content,
            });
            if out.len() == limit {
                return Ok(out);
            }
        }
    }
    // Rare path: one or more top doc_ids were orphaned; inspect the tail.
    if out.len() < limit && head_len < scored.len() {
        scored[head_len..].sort_by(cmp_desc);
        for &(doc_id, similarity) in &scored[head_len..] {
            if let Some((path, content)) = doc_stmt
                .query_row(params![doc_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .optional()?
            {
                out.push(VectorHit {
                    doc_id: path,
                    similarity,
                    content,
                });
                if out.len() == limit {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// Cosine similarity between two vectors.
///
/// Dimension-mismatched inputs return `0.0` rather than truncating to
/// the shorter length — see the T1 gotcha list. Zero-norm inputs also
/// return `0.0` (no division-by-zero panic).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let mut dot: f32 = 0.0;
    let mut norm_a: f32 = 0.0;
    let mut norm_b: f32 = 0.0;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        norm_a += a[i] * a[i];
        norm_b += b[i] * b[i];
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

// ─────────────────────────────────────────────────────────────────────
// FTS5 query building
// ─────────────────────────────────────────────────────────────────────

/// English stop words filtered out of FTS5 queries. Mirrors
/// `store.py::_STOP_WORDS` exactly.
const STOP_WORDS: &[&str] = &[
    "what", "how", "when", "where", "which", "who", "why", "does", "the", "and", "for", "are",
    "but", "not", "you", "all", "can", "has", "was", "its", "this", "that", "with", "from",
    "about", "into", "also", "been", "have", "will", "did", "our", "your", "their", "there",
    "some", "would", "could", "should", "make", "know", "just", "like", "very", "much", "more",
    "most", "only", "than", "them", "then", "they", "each", "want", "need", "tell", "please",
    "really", "think", "using", "used", "use",
];
const EDGE_ENTITY_PREFIX: &str = "__makakoo_edge__|";

fn is_stop(w: &str) -> bool {
    let lower = w.to_ascii_lowercase();
    STOP_WORDS.iter().any(|s| *s == lower)
}

/// Convert a natural-language query into an FTS5 MATCH expression.
/// Direct port of `store.py::_to_fts5_query`.
pub fn to_fts5_query(query: &str) -> String {
    // Strip everything that isn't alphanumeric, whitespace, `_`, or `"`.
    // Hyphens must become separators: unquoted `foo-bar*` is parsed by FTS5
    // as `foo` minus column/term `bar`, which breaks queries like makakoo-vps.
    let cleaned: String = query
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() || c == '_' || c == '"' {
                c
            } else {
                ' '
            }
        })
        .collect();

    let all_words: Vec<&str> = cleaned.split_whitespace().filter(|w| w.len() > 2).collect();
    let mut words: Vec<&str> = all_words.iter().copied().filter(|w| !is_stop(w)).collect();
    if words.is_empty() {
        // Fallback — match Python behaviour of skipping the stop filter.
        words = all_words;
    }
    if words.is_empty() {
        return String::new();
    }

    if words.len() == 1 {
        let w = words[0];
        return format!("\"{w}\" OR {w}*");
    }

    // Multi-word: phrase > NEAR > OR > prefix
    let take = 5.min(words.len());
    let phrase = words[..take].join(" ");
    let near_terms = words[..take]
        .iter()
        .map(|w| format!("\"{w}\""))
        .collect::<Vec<_>>()
        .join(" ");
    let near = format!("NEAR({near_terms}, 10)");
    let or_terms = words
        .iter()
        .map(|w| format!("\"{w}\""))
        .collect::<Vec<_>>()
        .join(" OR ");
    let prefix_terms = words
        .iter()
        .map(|w| format!("{w}*"))
        .collect::<Vec<_>>()
        .join(" OR ");

    format!("(\"{phrase}\") OR ({near}) OR ({or_terms}) OR ({prefix_terms})")
}

// ─────────────────────────────────────────────────────────────────────
// Journal recency boost
// ─────────────────────────────────────────────────────────────────────

const TEMPORAL_WORDS: &[&str] = &[
    "today",
    "yesterday",
    "recent",
    "recently",
    "latest",
    "last",
    "week",
    "tonight",
];

fn is_temporal_query(query: &str) -> bool {
    let lowered = query.to_ascii_lowercase();
    lowered
        .split_whitespace()
        .any(|w| TEMPORAL_WORDS.contains(&w))
}

/// Apply journal recency boost. Mirrors `store.py::search` lines 729–754.
/// `now` is injected so tests can pin the clock.
fn apply_recency_boost(
    score: f32,
    doc_type: &str,
    name: &str,
    query: &str,
    now: DateTime<Utc>,
) -> f32 {
    if doc_type != "journal" {
        return score;
    }
    // Convert `YYYY_MM_DD...` → `YYYY-MM-DD`.
    if name.len() < 10 {
        return score;
    }
    let date_part: String = name[..10]
        .chars()
        .map(|c| if c == '_' { '-' } else { c })
        .collect();
    let parsed = match NaiveDate::parse_from_str(&date_part, "%Y-%m-%d") {
        Ok(d) => d,
        Err(_) => return score,
    };
    let journal_dt = match Utc.from_local_datetime(&parsed.and_hms_opt(0, 0, 0).unwrap()) {
        chrono::LocalResult::Single(d) => d,
        _ => return score,
    };
    let days_ago = (now - journal_dt).num_days();
    if days_ago < 0 {
        return score; // future-dated journals: leave alone
    }
    let days_ago_f = days_ago as f32;

    if is_temporal_query(query) {
        if days_ago == 0 {
            score * 3.0
        } else if days_ago <= 1 {
            score * 2.5
        } else if days_ago <= 7 {
            score * 2.0
        } else if days_ago <= 30 {
            score * 1.3
        } else {
            score
        }
    } else if days_ago <= 7 {
        score * (1.0 + 0.3 * (1.0 - days_ago_f / 7.0))
    } else if days_ago <= 30 {
        score * (1.0 + 0.1 * (1.0 - days_ago_f / 30.0))
    } else {
        score
    }
}

// ─────────────────────────────────────────────────────────────────────
// SuperbrainStore
// ─────────────────────────────────────────────────────────────────────

/// Canonical SQLite-backed knowledge store: FTS5 full-text search,
/// little-endian f32 vector blobs with brute-force cosine similarity.
///
/// The struct is synchronous. Higher layers that need an async API
/// should wrap calls in `tokio::task::spawn_blocking`.
pub struct SuperbrainStore {
    conn: Arc<Mutex<Connection>>,
    path: PathBuf,
    #[cfg(test)]
    rebuild_lease_ms: std::sync::atomic::AtomicI64,
}

impl SuperbrainStore {
    /// Open or create a store at `path`. Runs migrations on every call.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = open_db(path)?;
        run_migrations(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: path.to_path_buf(),
            #[cfg(test)]
            rebuild_lease_ms: std::sync::atomic::AtomicI64::new(
                super::vector_claim::REBUILD_LEASE_MS,
            ),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_rebuild_lease_ms_for_test(&self, lease_ms: i64) {
        self.rebuild_lease_ms
            .store(lease_ms, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn rebuild_lease_ms(&self) -> i64 {
        #[cfg(test)]
        {
            self.rebuild_lease_ms
                .load(std::sync::atomic::Ordering::SeqCst)
        }
        #[cfg(not(test))]
        {
            super::vector_claim::REBUILD_LEASE_MS
        }
    }

    /// Return the path the store was opened from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Clone the inner connection handle. Used by subsystems that
    /// construct their own helpers against the same sqlite file
    /// (e.g. SANCHO's MemoryPromoter wrapper).
    pub fn conn_arc(&self) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.conn)
    }

    /// Return up to `limit` (doc_id, content) pairs for documents that
    /// have no row in `brain_vectors`. Used by SANCHO's nightly
    /// `superbrain_sync_embed` handler to find orphaned docs and embed
    /// them without re-indexing the whole corpus.
    pub fn docs_missing_vectors(&self, limit: usize) -> Result<Vec<(String, String)>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT d.path, d.content
             FROM brain_docs d
             LEFT JOIN brain_vectors v ON v.doc_id = d.id
             WHERE v.doc_id IS NULL
             ORDER BY d.updated_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            let path: String = row.get(0)?;
            let content: String = row.get(1)?;
            Ok((path, content))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ───────── write path ─────────

    /// Upsert a document. `doc_id` is stored in the `path` column.
    ///
    /// `metadata` is accepted as an arbitrary JSON value. When it's a
    /// JSON array of strings it is stored verbatim in the `entities`
    /// column (matching Python's wikilink-extraction format). Otherwise
    /// wikilinks are extracted from `content` and used instead, so the
    /// entity-graph rebuild stays consistent.
    pub fn write_document(
        &self,
        doc_id: &str,
        content: &str,
        doc_type: &str,
        metadata: Value,
    ) -> Result<()> {
        self.write_document_with_source(
            doc_id,
            content,
            doc_type,
            metadata,
            SourceMetadata::canonical(None),
        )
    }

    pub fn write_document_with_source(
        &self,
        doc_id: &str,
        content: &str,
        doc_type: &str,
        metadata: Value,
        source: SourceMetadata,
    ) -> Result<()> {
        self.write_document_with_source_and_stat(
            doc_id, content, doc_type, metadata, source, None, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_document_with_source_and_stat(
        &self,
        doc_id: &str,
        content: &str,
        doc_type: &str,
        metadata: Value,
        source: SourceMetadata,
        file_mtime_ns: Option<i64>,
        file_size: Option<i64>,
    ) -> Result<()> {
        let entities = normalize_entities(&metadata, content);
        let entities_json = serde_json::to_string(&entities)?;
        let fts_entities_json = entities_for_fts_json(&entities)?;
        let content_hash = blake3::hash(content.as_bytes()).to_hex().to_string();
        let name = derive_name(doc_id);
        let char_count = content.chars().count() as i64;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Fetch the pre-existing row's rowid + FTS column values (if any)
        // so we can issue a matching 'delete' into the external-content
        // FTS5 shadow before overwriting. External-content FTS5 does NOT
        // auto-sync — we must mirror every write into `brain_fts`.
        let existing: Option<(i64, String, String, String)> = tx
            .query_row(
                "SELECT id, name, content, entities FROM brain_docs WHERE path = ?1",
                params![doc_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((rid, old_name, old_content, old_entities)) = &existing {
            // The upsert preserves the row ID. Invalidate the previous text's
            // vector in the same transaction so the next top-up sees this edit.
            if old_content != content {
                tx.execute("DELETE FROM brain_vectors WHERE doc_id = ?1", params![rid])?;
            }
            let old_fts_entities = stored_entities_for_fts_json(old_entities)?;
            tx.execute(
                "INSERT INTO brain_fts(brain_fts, rowid, name, content, entities)
                 VALUES ('delete', ?1, ?2, ?3, ?4)",
                params![rid, old_name, old_content, old_fts_entities],
            )?;
        }
        tx.execute(
            "INSERT INTO brain_docs
                (path, name, doc_type, content, content_hash, entities, char_count,
                 source_name, source_type, source_role, relative_path,
                 file_mtime_ns, file_size, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, datetime('now'))
             ON CONFLICT(path) DO UPDATE SET
                 name = excluded.name,
                 doc_type = excluded.doc_type,
                 content = excluded.content,
                 content_hash = excluded.content_hash,
                 entities = excluded.entities,
                 char_count = excluded.char_count,
                 source_name = excluded.source_name,
                 source_type = excluded.source_type,
                 source_role = excluded.source_role,
                 relative_path = excluded.relative_path,
                 file_mtime_ns = excluded.file_mtime_ns,
                 file_size = excluded.file_size,
                 updated_at = excluded.updated_at",
            params![
                doc_id,
                name,
                doc_type,
                content,
                content_hash,
                entities_json,
                char_count,
                source.source_name,
                source.source_type,
                source.source_role,
                source.relative_path,
                file_mtime_ns,
                file_size,
            ],
        )?;
        let rid: i64 = match existing {
            Some((id, _, _, _)) => id,
            None => tx.query_row(
                "SELECT id FROM brain_docs WHERE path = ?1",
                params![doc_id],
                |row| row.get(0),
            )?,
        };
        tx.execute(
            "INSERT INTO brain_fts(rowid, name, content, entities)
             VALUES (?1, ?2, ?3, ?4)",
            params![rid, name, content, fts_entities_json],
        )?;
        tx.execute(
            "INSERT INTO cache (key, value) VALUES (?1, '1')
             ON CONFLICT(key) DO UPDATE SET value = '1'",
            params![GRAPH_DIRTY_CACHE_KEY],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Delete a document and its vector (if any).
    pub fn delete_document(&self, doc_id: &str) -> Result<()> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Resolve FTS columns + rowid before the DELETE so we can mirror
        // the removal into `brain_fts` (external-content FTS5 does not
        // auto-sync).
        let existing: Option<(i64, String, String, String)> = tx
            .query_row(
                "SELECT id, name, content, entities FROM brain_docs WHERE path = ?1",
                params![doc_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((rid, name, content, entities)) = existing {
            let fts_entities = stored_entities_for_fts_json(&entities)?;
            tx.execute(
                "INSERT INTO brain_fts(brain_fts, rowid, name, content, entities)
                 VALUES ('delete', ?1, ?2, ?3, ?4)",
                params![rid, name, content, fts_entities],
            )?;
            tx.execute("DELETE FROM brain_vectors WHERE doc_id = ?1", params![rid])?;
            tx.execute(
                "INSERT INTO cache (key, value) VALUES (?1, '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                params![GRAPH_DIRTY_CACHE_KEY],
            )?;
        }
        tx.execute("DELETE FROM brain_docs WHERE path = ?1", params![doc_id])?;
        tx.commit()?;
        Ok(())
    }

    // ───────── read path ─────────

    /// Fetch a document by id, or `None` if missing.
    pub fn get_document(&self, doc_id: &str) -> Result<Option<Document>> {
        let conn = self.lock_conn()?;
        let row = conn
            .query_row(
                "SELECT path, content, doc_type, updated_at, entities,
                        source_name, source_type, source_role, relative_path
                 FROM brain_docs WHERE path = ?1",
                params![doc_id],
                row_to_document,
            )
            .optional()?;
        Ok(row)
    }

    /// FTS5 full-text search. Returns up to `limit` hits ordered by
    /// BM25 score (higher = better after the sign flip), with journal
    /// recency boost applied.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let fts_query = to_fts5_query(query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn()?;
        let sql = "SELECT d.path, d.doc_type, d.content, d.entities, d.name,
                          d.source_name, d.source_type, d.source_role, d.relative_path,
                          bm25(brain_fts, 5.0, 1.0, 2.0) AS score
                   FROM brain_fts f
                   JOIN brain_docs d ON f.rowid = d.id
                   WHERE brain_fts MATCH ?1
                   ORDER BY score
                   LIMIT ?2";
        let mut stmt = conn.prepare(sql)?;
        let raw_limit = limit.max(1) as i64;
        // Over-fetch slightly so the post-boost re-sort doesn't starve.
        let fetch_limit = (raw_limit * 3).max(raw_limit);
        let rows = stmt.query_map(params![fts_query, fetch_limit], |row| {
            let path: String = row.get(0)?;
            let doc_type: String = row.get(1)?;
            let content: String = row.get(2)?;
            let entities: Option<String> = row.get(3)?;
            let name: String = row.get(4)?;
            let source_name: Option<String> = row.get(5)?;
            let source_type: Option<String> = row.get(6)?;
            let source_role: Option<String> = row.get(7)?;
            let relative_path: Option<String> = row.get(8)?;
            let raw_score: f64 = row.get(9)?;
            Ok((
                path,
                doc_type,
                content,
                entities,
                name,
                source_name,
                source_type,
                source_role,
                relative_path,
                raw_score,
            ))
        })?;

        let now = Utc::now();
        let mut hits: Vec<SearchHit> = Vec::new();
        for row in rows {
            let (
                path,
                doc_type,
                content,
                entities,
                name,
                source_name,
                source_type,
                source_role,
                relative_path,
                raw_score,
            ) = row?;
            // FTS5 BM25: raw is negative; flip so higher = better.
            let flipped = (-raw_score) as f32;
            let boosted = apply_recency_boost(flipped, &doc_type, &name, query, now);
            let metadata = entities
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(Value::Array(Vec::new()));
            hits.push(SearchHit {
                doc_id: path,
                content,
                doc_type,
                score: boosted,
                metadata,
                source_name: source_name.unwrap_or_else(|| "default".to_string()),
                source_type: source_type.unwrap_or_else(|| "logseq".to_string()),
                source_role: source_role.unwrap_or_else(|| "canonical".to_string()),
                relative_path,
            });
        }
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(limit);
        Ok(hits)
    }

    /// Return the most recently updated documents. Optional `doc_type`
    /// filter restricts the result set.
    pub fn recent(&self, limit: usize, doc_type: Option<&str>) -> Result<Vec<SearchHit>> {
        let conn = self.lock_conn()?;
        let (sql, params_vec): (&str, Vec<String>) = match doc_type {
            Some(dt) => (
                "SELECT path, doc_type, content, entities, 0.0 AS score,
                        source_name, source_type, source_role, relative_path
                 FROM brain_docs WHERE doc_type = ?1
                 ORDER BY updated_at DESC LIMIT ?2",
                vec![dt.to_string(), limit.to_string()],
            ),
            None => (
                "SELECT path, doc_type, content, entities, 0.0 AS score,
                        source_name, source_type, source_role, relative_path
                 FROM brain_docs
                 ORDER BY updated_at DESC LIMIT ?1",
                vec![limit.to_string()],
            ),
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query(params_from_iter(params_vec.iter()))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(row_to_search_hit(row)?);
        }
        Ok(out)
    }

    // ───────── vectors ─────────

    /// Store (or replace) the embedding for `doc_id`. The document must
    /// already exist — otherwise `NotFound` is returned.
    pub fn store_vector(&self, doc_id: &str, vec: &[f32]) -> Result<()> {
        self.store_vector_with_model(doc_id, vec, "unknown")
    }

    /// Brute-force cosine similarity search. Any hit below the 0.3
    /// similarity floor is dropped. Returns empty if vectors are stale or
    /// rebuilding, and delegates to per-model filtering when an active model
    /// is recorded.
    /// Test-only since S078 C11: it passed the active model as the query model,
    /// so its model check could never fail. Production callers use
    /// `vector_search_for_model` with the model their query vector came from.
    #[cfg(test)]
    pub(crate) fn vector_search(&self, query_vec: &[f32], limit: usize) -> Result<Vec<VectorHit>> {
        let status = self.vector_status()?;
        if status.index_state != super::folder_index::IndexModelState::Ready {
            return Ok(Vec::new());
        }
        if let Some(active_model) = status.embed_model.as_deref() {
            return self.vector_search_for_model(query_vec, active_model, limit);
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let query_norm = vector_norm(query_vec);
        if query_norm == 0.0 {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn()?;
        let distinct_models: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT COALESCE(model, 'unknown')) FROM brain_vectors",
            [],
            |r| r.get(0),
        )?;
        if distinct_models > 1 {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare("SELECT doc_id, embedding FROM brain_vectors")?;
        let mut rows = stmt.query([])?;
        let mut scored: Vec<(i64, f32)> = Vec::new();
        while let Some(row) = rows.next()? {
            let doc_id: i64 = row.get(0)?;
            let blob = row.get_ref(1)?.as_blob().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Blob,
                    Box::new(e),
                )
            })?;
            let sim = cosine_similarity_le_bytes(query_vec, query_norm, blob);
            if sim > 0.3 {
                scored.push((doc_id, sim));
            }
        }
        drop(rows);
        drop(stmt);
        fetch_top_vector_hits(&conn, scored, limit)
    }

    // ───────── stats ─────────

    /// Number of documents in `brain_docs`.
    pub fn count(&self) -> Result<usize> {
        let conn = self.lock_conn()?;
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM brain_docs", [], |r| r.get(0))?;
        Ok(n as usize)
    }

    /// Summary stats for observability.
    pub fn stats(&self) -> Result<StoreStats> {
        let conn = self.lock_conn()?;
        let docs: i64 = conn.query_row("SELECT COUNT(*) FROM brain_docs", [], |r| r.get(0))?;
        let vectors: i64 =
            conn.query_row("SELECT COUNT(*) FROM brain_vectors", [], |r| r.get(0))?;
        drop(conn);
        let size_bytes = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        Ok(StoreStats {
            doc_count: docs as usize,
            vector_count: vectors as usize,
            size_bytes,
        })
    }

    // ───────── internal ─────────

    pub(crate) fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| MakakooError::internal("superbrain store mutex poisoned"))
    }
}

// ─────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────

/// Extract the filename stem from a path-like doc_id for the `name`
/// column. Mirrors Python's `file_path.stem`. For non-path doc_ids the
/// trailing segment is used verbatim.
fn derive_name(doc_id: &str) -> String {
    let trimmed = doc_id.trim_end_matches(['/', '\\']);
    let segment = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    // Strip a single `.md`/`.txt`/etc. extension.
    match segment.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => segment.to_string(),
    }
}

/// Normalise the caller-supplied metadata into a `Vec<String>` suitable
/// for the `entities` column. If metadata is already `["a", "b"]` we
/// keep it as-is; otherwise we extract `[[wikilinks]]` from `content`.
fn normalize_entities(metadata: &Value, content: &str) -> Vec<String> {
    if let Value::Array(items) = metadata {
        let all_strings = items.iter().all(|v| v.is_string());
        if all_strings {
            return items
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
        }
    }
    extract_wikilinks(content)
}

fn entities_for_fts_json(entities: &[String]) -> Result<String> {
    let searchable: Vec<String> = entities
        .iter()
        .map(|entity| {
            entity
                .strip_prefix(EDGE_ENTITY_PREFIX)
                .and_then(|rest| rest.split_once('|').map(|(_, object)| object.to_string()))
                .unwrap_or_else(|| entity.clone())
        })
        .collect();
    Ok(serde_json::to_string(&searchable)?)
}

fn stored_entities_for_fts_json(raw: &str) -> Result<String> {
    let entities: Vec<String> = serde_json::from_str(raw)?;
    entities_for_fts_json(&entities)
}

/// Find `[[Target]]` wikilinks in `content`, deduplicated, in first-seen
/// order. Mirrors `WIKILINK_RE = re.compile(r"\[\[([^\]]+)\]\]")`.
fn extract_wikilinks(content: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes = content.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'[' && bytes[i + 1] == b'[' {
            if let Some(end) = content[i + 2..].find("]]") {
                let start = i + 2;
                let candidate = &content[start..start + end];
                if !candidate.is_empty()
                    && !candidate.contains(']')
                    && !out.contains(&candidate.to_string())
                {
                    out.push(candidate.to_string());
                }
                i = start + end + 2;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn row_to_document(row: &Row<'_>) -> rusqlite::Result<Document> {
    let doc_id: String = row.get(0)?;
    let content: String = row.get(1)?;
    let doc_type: String = row.get(2)?;
    let updated_at: String = row.get(3)?;
    let entities: Option<String> = row.get(4)?;
    let source_name: Option<String> = row.get(5)?;
    let source_type: Option<String> = row.get(6)?;
    let source_role: Option<String> = row.get(7)?;
    let relative_path: Option<String> = row.get(8)?;
    let created_at = parse_sqlite_datetime(&updated_at).unwrap_or_else(Utc::now);
    let metadata = entities
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Array(Vec::new()));
    Ok(Document {
        doc_id,
        content,
        doc_type,
        created_at,
        metadata,
        source_name: source_name.unwrap_or_else(|| "default".to_string()),
        source_type: source_type.unwrap_or_else(|| "logseq".to_string()),
        source_role: source_role.unwrap_or_else(|| "canonical".to_string()),
        relative_path,
    })
}

fn row_to_search_hit(row: &Row<'_>) -> rusqlite::Result<SearchHit> {
    let doc_id: String = row.get(0)?;
    let doc_type: String = row.get(1)?;
    let content: String = row.get(2)?;
    let entities: Option<String> = row.get(3)?;
    let score: f64 = row.get(4)?;
    let source_name: Option<String> = row.get(5)?;
    let source_type: Option<String> = row.get(6)?;
    let source_role: Option<String> = row.get(7)?;
    let relative_path: Option<String> = row.get(8)?;
    let metadata = entities
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Array(Vec::new()));
    Ok(SearchHit {
        doc_id,
        content,
        doc_type,
        score: score as f32,
        metadata,
        source_name: source_name.unwrap_or_else(|| "default".to_string()),
        source_type: source_type.unwrap_or_else(|| "logseq".to_string()),
        source_role: source_role.unwrap_or_else(|| "canonical".to_string()),
        relative_path,
    })
}

fn parse_sqlite_datetime(s: &str) -> Option<DateTime<Utc>> {
    // SQLite `datetime('now')` emits `YYYY-MM-DD HH:MM:SS`.
    let with_t = s.replace(' ', "T");
    let with_z = format!("{with_t}Z");
    DateTime::parse_from_rfc3339(&with_z)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn tmp_store() -> (TempDir, SuperbrainStore) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("superbrain.db");
        let store = SuperbrainStore::open(&path).unwrap();
        (dir, store)
    }

    #[test]
    fn editing_content_invalidates_the_vector_but_reindexing_does_not() {
        let (_dir, store) = tmp_store();
        let write = |text| {
            store
                .write_document("one.md", text, "page", json!([]))
                .unwrap()
        };
        write("original");
        store
            .store_vector_with_model("one.md", &[1., 0.], "test-model")
            .unwrap();
        write("original");
        assert!(store.docs_missing_vectors(1).unwrap().is_empty());
        write("changed");
        assert_eq!(
            store.docs_missing_vectors(1).unwrap(),
            vec![("one.md".to_string(), "changed".to_string())]
        );
    }

    #[test]
    fn cosine_dim_mismatch_returns_zero() {
        let a = vec![1.0_f32, 0.0, 0.0];
        let b = vec![1.0_f32, 0.0, 0.0, 0.0];
        assert_eq!(cosine_similarity(&a, &b), 0.0);
    }

    #[test]
    fn cosine_zero_vector_returns_zero() {
        let a = vec![0.0_f32, 0.0, 0.0];
        let b = vec![1.0_f32, 1.0, 1.0];
        assert_eq!(cosine_similarity(&a, &b), 0.0);
    }

    #[test]
    fn cosine_orthogonal_and_parallel() {
        let a = vec![1.0_f32, 0.0];
        let b = vec![0.0_f32, 1.0];
        assert!((cosine_similarity(&a, &b) - 0.0).abs() < 1e-6);
        let c = vec![2.0_f32, 0.0];
        assert!((cosine_similarity(&a, &c) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn f32_le_round_trip() {
        // b"\x00\x00\x80\x3f" must equal 1.0_f32 in little-endian.
        assert_eq!(unpack_vector(&[0x00, 0x00, 0x80, 0x3f]), vec![1.0_f32]);
        let original = vec![0.0_f32, 1.0, -1.5, 7.125, -42.0];
        let blob = pack_vector(&original);
        assert_eq!(blob.len(), original.len() * 4);
        assert_eq!(unpack_vector(&blob), original);
        // First 4 bytes of the packed 1.0 must be the canonical LE form.
        assert_eq!(&blob[4..8], &[0x00, 0x00, 0x80, 0x3f]);
    }

    #[test]
    fn write_and_get_document() {
        let (_dir, store) = tmp_store();
        store
            .write_document(
                "/brain/pages/Makakoo OS.md",
                "Hello from [[Makakoo OS]] and [[Harvey]]",
                "page",
                json!(["Makakoo OS", "Harvey"]),
            )
            .unwrap();
        let doc = store
            .get_document("/brain/pages/Makakoo OS.md")
            .unwrap()
            .expect("doc exists");
        assert_eq!(doc.doc_type, "page");
        assert!(doc.content.contains("Harvey"));
        let metadata = doc.metadata.as_array().unwrap();
        assert_eq!(metadata.len(), 2);
        assert_eq!(store.count().unwrap(), 1);
    }

    #[test]
    fn write_document_is_idempotent_upsert() {
        let (_dir, store) = tmp_store();
        store
            .write_document("doc1", "first version", "page", json!([]))
            .unwrap();
        store
            .write_document("doc1", "second version", "page", json!([]))
            .unwrap();
        assert_eq!(store.count().unwrap(), 1);
        let doc = store.get_document("doc1").unwrap().unwrap();
        assert_eq!(doc.content, "second version");
    }

    #[test]
    fn delete_document_removes_row_and_vector() {
        let (_dir, store) = tmp_store();
        store
            .write_document("doc1", "some content body", "page", json!([]))
            .unwrap();
        store.store_vector("doc1", &[0.1, 0.2, 0.3]).unwrap();
        assert_eq!(store.stats().unwrap().vector_count, 1);
        store.delete_document("doc1").unwrap();
        assert_eq!(store.count().unwrap(), 0);
        assert_eq!(store.stats().unwrap().vector_count, 0);
    }

    #[test]
    fn transformed_graph_entities_are_deleted_from_fts_exactly() {
        let (_dir, store) = tmp_store();
        store
            .write_document(
                "doc1",
                "first body",
                "page",
                json!(["__makakoo_edge__|depends_on|OldTarget"]),
            )
            .unwrap();
        assert_eq!(store.search("OldTarget", 10).unwrap().len(), 1);

        store
            .write_document(
                "doc1",
                "second body",
                "page",
                json!(["__makakoo_edge__|depends_on|NewTarget"]),
            )
            .unwrap();
        assert!(store.search("OldTarget", 10).unwrap().is_empty());
        assert_eq!(store.search("NewTarget", 10).unwrap().len(), 1);

        store.delete_document("doc1").unwrap();
        assert!(store.search("NewTarget", 10).unwrap().is_empty());
    }

    #[test]
    fn fts5_finds_terms() {
        let (_dir, store) = tmp_store();
        store
            .write_document(
                "pages/polymarket.md",
                "Polymarket arbitrage agent trades on election markets",
                "page",
                json!([]),
            )
            .unwrap();
        store
            .write_document(
                "pages/harvey.md",
                "Harvey is a cognitive extension for the user",
                "page",
                json!([]),
            )
            .unwrap();
        let hits = store.search("polymarket", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, "pages/polymarket.md");
        assert!(
            hits[0].score > 0.0,
            "BM25 score must be positive after flip"
        );
    }

    #[test]
    fn write_document_derives_name_from_windows_paths() {
        assert_eq!(
            derive_name(r"C:\Users\runner\MAKAKOO\data\Brain\pages\Roadmap.canvas"),
            "Roadmap"
        );
    }

    #[test]
    fn fts5_accent_folding_porter_unicode61() {
        let (_dir, store) = tmp_store();
        store
            .write_document("pages/cafe.md", "I met her at the café", "page", json!([]))
            .unwrap();
        store
            .write_document(
                "pages/naive.md",
                "The naïve implementation was fast enough",
                "page",
                json!([]),
            )
            .unwrap();
        let cafe_hits = store.search("cafe", 10).unwrap();
        assert!(
            cafe_hits.iter().any(|h| h.doc_id == "pages/cafe.md"),
            "unicode61 must fold `café` → `cafe`"
        );
        let naive_hits = store.search("naive", 10).unwrap();
        assert!(
            naive_hits.iter().any(|h| h.doc_id == "pages/naive.md"),
            "unicode61 must fold `naïve` → `naive`"
        );
    }

    #[test]
    fn vector_search_respects_0_3_floor() {
        let (_dir, store) = tmp_store();
        store
            .write_document("a", "alpha content body one", "page", json!([]))
            .unwrap();
        store
            .write_document("b", "beta content body two", "page", json!([]))
            .unwrap();
        // Near-orthogonal vectors: cosine ≈ 0.14 < 0.3 floor.
        store.store_vector("a", &[1.0, 0.1, 0.0]).unwrap();
        store.store_vector("b", &[1.0, 0.0, 0.0]).unwrap();
        let hits = store.vector_search(&[0.1, 1.0, 0.0], 10).unwrap();
        assert!(
            hits.is_empty(),
            "expected floor to drop both hits, got {hits:?}"
        );

        // Add one obviously similar vector.
        store
            .write_document("c", "closely aligned vector", "page", json!([]))
            .unwrap();
        store.store_vector("c", &[0.0, 1.0, 0.0]).unwrap();
        let hits2 = store.vector_search(&[0.1, 1.0, 0.0], 10).unwrap();
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].doc_id, "c");
        assert!(hits2[0].similarity > 0.9);
    }

    #[test]
    fn vector_search_ignores_dim_mismatch_rows() {
        let (_dir, store) = tmp_store();
        store
            .write_document("a", "three-dim vector holder", "page", json!([]))
            .unwrap();
        store
            .write_document("b", "four-dim vector holder", "page", json!([]))
            .unwrap();
        store.store_vector("a", &[1.0, 0.0, 0.0]).unwrap();
        store.store_vector("b", &[1.0, 0.0, 0.0, 0.0]).unwrap();
        // Query dim = 3, so doc b falls out via cosine-returns-0.0.
        let hits = store.vector_search(&[1.0, 0.0, 0.0], 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, "a");
    }

    #[test]
    fn journal_recency_boost_lifts_recent_over_old() {
        let now = Utc::now();
        let today = now.format("%Y_%m_%d").to_string();
        // A 45-day-old journal date stem.
        let old_date = (now - chrono::Duration::days(45))
            .format("%Y_%m_%d")
            .to_string();

        // Same baseline score, journal doc_type, query is temporal-neutral.
        // The recent one gets the standard (1 + 0.3 * (1 - days/7)) boost,
        // the old one falls outside both windows → unchanged.
        let boosted_recent = apply_recency_boost(10.0, "journal", &today, "polymarket", now);
        let boosted_old = apply_recency_boost(10.0, "journal", &old_date, "polymarket", now);
        assert!(
            boosted_recent > boosted_old,
            "recent journal ({boosted_recent}) should rank above old ({boosted_old})"
        );
        // Non-journal stays untouched.
        let page_score = apply_recency_boost(10.0, "page", &today, "polymarket", now);
        assert_eq!(page_score, 10.0);
    }

    #[test]
    fn journal_recency_boost_temporal_triples_today() {
        let now = Utc::now();
        let today = now.format("%Y_%m_%d").to_string();
        let boosted = apply_recency_boost(4.0, "journal", &today, "what happened today", now);
        assert!(
            (boosted - 12.0).abs() < 1e-4,
            "today + temporal → ×3.0, got {boosted}"
        );
    }

    #[test]
    fn search_orders_recent_journal_above_old_on_ties() {
        let (_dir, store) = tmp_store();
        let now = Utc::now();
        let today = now.format("%Y_%m_%d").to_string();
        let old = (now - chrono::Duration::days(40))
            .format("%Y_%m_%d")
            .to_string();
        // Same content so BM25 scores tie; recency boost breaks the tie.
        store
            .write_document(
                &format!("journals/{today}.md"),
                "polymarket arbitrage polymarket",
                "journal",
                json!([]),
            )
            .unwrap();
        store
            .write_document(
                &format!("journals/{old}.md"),
                "polymarket arbitrage polymarket",
                "journal",
                json!([]),
            )
            .unwrap();
        let hits = store.search("polymarket", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(
            hits[0].doc_id.contains(&today),
            "recent journal must sort first; hits={hits:?}"
        );
    }

    #[test]
    fn recent_returns_newest_first() {
        let (_dir, store) = tmp_store();
        store
            .write_document("a", "first doc", "page", json!([]))
            .unwrap();
        // SQLite `datetime('now')` has 1-second resolution; sleep to
        // guarantee distinct updated_at stamps without racing.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        store
            .write_document("b", "second doc", "page", json!([]))
            .unwrap();
        let hits = store.recent(10, None).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].doc_id, "b");
    }

    #[test]
    fn recent_filters_by_doc_type() {
        let (_dir, store) = tmp_store();
        store
            .write_document("p1", "page content", "page", json!([]))
            .unwrap();
        store
            .write_document("j1", "journal content", "journal", json!([]))
            .unwrap();
        let journal_only = store.recent(10, Some("journal")).unwrap();
        assert_eq!(journal_only.len(), 1);
        assert_eq!(journal_only[0].doc_id, "j1");
    }

    #[test]
    fn store_vector_on_missing_doc_errors() {
        let (_dir, store) = tmp_store();
        let err = store.store_vector("ghost", &[1.0, 2.0]).unwrap_err();
        assert!(matches!(err, MakakooError::NotFound(_)));
    }

    #[test]
    fn to_fts5_query_single_word() {
        let q = to_fts5_query("polymarket");
        assert_eq!(q, "\"polymarket\" OR polymarket*");
    }

    #[test]
    fn to_fts5_query_filters_stopwords_and_builds_compound() {
        let q = to_fts5_query("What is the polymarket arbitrage agent?");
        // Stop-word filter drops What/is/the → phrase starts with polymarket.
        assert!(q.contains("(\"polymarket arbitrage agent\")"), "got: {q}");
        assert!(q.contains("NEAR("), "got: {q}");
        assert!(q.contains("polymarket*"), "got: {q}");
    }

    #[test]
    fn to_fts5_query_empty_when_all_short() {
        let q = to_fts5_query("a an");
        assert_eq!(q, "");
    }

    #[test]
    fn to_fts5_query_splits_hyphenated_terms_for_prefix_safety() {
        let q = to_fts5_query("Donna Telegram bot makakoo-vps");
        assert!(q.contains("\"makakoo\""), "got: {q}");
        assert!(q.contains("\"vps\""), "got: {q}");
        assert!(!q.contains("makakoo-vps*"), "got: {q}");
    }

    #[test]
    fn extract_wikilinks_dedupes_and_preserves_order() {
        let links = extract_wikilinks("see [[Harvey]] and [[Makakoo OS]], also [[Harvey]] again");
        assert_eq!(links, vec!["Harvey".to_string(), "Makakoo OS".to_string()]);
    }

    #[test]
    fn normalize_entities_falls_back_to_wikilink_extraction() {
        let md = json!({"not": "an array"});
        let ents = normalize_entities(&md, "hi [[Foo]] [[Bar]]");
        assert_eq!(ents, vec!["Foo".to_string(), "Bar".to_string()]);
    }

    #[test]
    fn stats_reflects_counts_and_size() {
        let (_dir, store) = tmp_store();
        store
            .write_document("a", "alpha", "page", json!([]))
            .unwrap();
        store
            .write_document("b", "beta", "page", json!([]))
            .unwrap();
        store.store_vector("a", &[0.1, 0.2, 0.3]).unwrap();
        let s = store.stats().unwrap();
        assert_eq!(s.doc_count, 2);
        assert_eq!(s.vector_count, 1);
        assert!(s.size_bytes > 0);
    }

    #[test]
    fn cosine_similarity_le_bytes_matches_unpacked_across_edge_cases() {
        // High-dimensional positive + negative values (1024-dim like Qwen3-Embedding).
        let q: Vec<f32> = (0..1024)
            .map(|i| ((i as f32) * 0.137).sin() - 0.25)
            .collect();
        let b: Vec<f32> = (0..1024)
            .map(|i| ((i as f32) * 0.293).cos() + 0.15)
            .collect();
        let blob = pack_vector(&b);
        let qn = vector_norm(&q);
        let expected = cosine_similarity(&q, &b);
        let fast = cosine_similarity_le_bytes(&q, qn, &blob);
        assert!(
            (fast - expected).abs() < 1e-6,
            "expected {expected}, got {fast}"
        );

        // Trailing non-multiple-of-4 bytes match unpack_vector truncation.
        let mut padded = pack_vector(&[1.0_f32, -2.0, 3.0]);
        padded.extend_from_slice(&[0xde, 0xad]);
        let q3 = [0.5_f32, -1.0, 1.5];
        let exp3 = cosine_similarity(&q3, &unpack_vector(&padded));
        let fast3 = cosine_similarity_le_bytes(&q3, vector_norm(&q3), &padded);
        assert!((fast3 - exp3).abs() < 1e-6);

        // Dimension mismatch returns 0.0.
        assert_eq!(
            cosine_similarity_le_bytes(&[1.0, 0.0], 1.0, &pack_vector(&[1.0, 0.0, 0.0])),
            0.0
        );
        // Zero-norm query or stored blob returns 0.0.
        assert_eq!(
            cosine_similarity_le_bytes(&[0.0, 0.0], 0.0, &pack_vector(&[1.0, 1.0])),
            0.0
        );
        assert_eq!(
            cosine_similarity_le_bytes(
                &[1.0, 1.0],
                vector_norm(&[1.0, 1.0]),
                &pack_vector(&[0.0, 0.0])
            ),
            0.0
        );
        // Non-finite query or stored vector returns 0.0 (never NaN/Inf).
        assert_eq!(
            cosine_similarity_le_bytes(
                &[1.0, 0.0, 0.0, 0.0],
                1.0,
                &pack_vector(&[f32::NAN, 1.0, 0.0, 0.0])
            ),
            0.0
        );
        assert_eq!(
            cosine_similarity_le_bytes(
                &[1.0, 0.0, 0.0, 0.0],
                1.0,
                &pack_vector(&[f32::INFINITY, 1.0, 0.0, 0.0])
            ),
            0.0
        );
        // Odd dimensions > 4 verify 4-lane SIMD loop + scalar tail equivalence.
        let q7 = [0.2f32, -0.5, 0.8, 0.1, -0.3, 0.6, 0.4];
        let b7 = [0.9f32, 0.2, -0.1, 0.7, 0.5, -0.4, 0.3];
        let exp7 = cosine_similarity(&q7, &b7);
        let fast7 = cosine_similarity_le_bytes(&q7, vector_norm(&q7), &pack_vector(&b7));
        assert!((fast7 - exp7).abs() < 1e-6);
    }

    #[test]
    fn vector_search_for_model_ranks_top_k_without_reading_non_winning_content() {
        let (_dir, store) = tmp_store();
        for i in 0..20usize {
            store
                .write_document(
                    &format!("pages/doc_{i}.md"),
                    &format!("body for doc {i}"),
                    "page",
                    json!([]),
                )
                .unwrap();
            let angle = (i as f32) * 0.05;
            store
                .store_vector_with_model(
                    &format!("pages/doc_{i}.md"),
                    &[angle.cos(), angle.sin(), 0.0, 0.0],
                    "qwen3-test",
                )
                .unwrap();
        }
        store
            .set_vectors_ready("qwen3-test", 4, "ail-embed-bulk", Some("ail-embed"))
            .unwrap();

        let hits = store
            .vector_search_for_model(&[1.0, 0.0, 0.0, 0.0], "qwen3-test", 3)
            .unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].doc_id, "pages/doc_0.md");
        assert_eq!(hits[0].content, "body for doc 0");
        assert_eq!(hits[1].doc_id, "pages/doc_1.md");
        assert_eq!(hits[2].doc_id, "pages/doc_2.md");
        assert!(hits[0].similarity >= hits[1].similarity);
        assert!(hits[1].similarity >= hits[2].similarity);

        // limit == 0 returns empty immediately.
        assert!(store
            .vector_search_for_model(&[1.0, 0.0, 0.0, 0.0], "qwen3-test", 0)
            .unwrap()
            .is_empty());
    }
}
