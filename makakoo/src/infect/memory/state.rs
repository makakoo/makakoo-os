//! Durable memory-only infect state: revocations, ownership ledger, and
//! hash-only crash-recovery pending ops.
//!
//! Stored in a HOME-scoped directory independent of `MAKAKOO_HOME`:
//! `${XDG_STATE_HOME:-$HOME/.local/state}/makakoo/memory-infect.json`
//! (directory mode `0700`, file mode `0600`, atomic writes).
//!
//! Never stores arbitrary user config content — only hashes, non-secret
//! Makakoo-owned entry/separator bytes, and hashed anchor metadata.
//!
//! Schema validation is strictly fail-closed: incomplete, mistyped,
//! unknown-version, symlinked, or unreadable state is rejected so no writer
//! can bypass a durable revocation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::safe_fs::{atomic_write_bytes, read_regular_file_bytes};
use crate::infect::config_lock::{ensure_private_dir, xdg_state_base, ConfigFileLock};

pub const STATE_SCHEMA_VERSION: u32 = 1;
pub const WRITER_VERSION: &str = "1";
pub const STATE_SUBDIR: &str = "makakoo";
pub const STATE_FILENAME: &str = "memory-infect.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryInfectState {
    pub schema_version: u32,
    pub revocations: BTreeMap<String, RevocationRecord>,
    pub entries: Vec<LedgerEntry>,
    pub pending_ops: Vec<PendingOp>,
}

impl Default for MemoryInfectState {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            revocations: BTreeMap::new(),
            entries: Vec::new(),
            pending_ops: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RevocationRecord {
    pub revoked_at: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum LedgerEntryState {
    Owned,
    Conflict,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EditKind {
    MarkdownBlock,
    OpencodeJson,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LedgerEntry {
    pub host: String,
    pub resolved_real_path: String,
    pub block_id: String,
    pub created_file: bool,
    pub pre_write_file_sha256: Option<String>,
    pub post_write_file_sha256: String,
    /// Exact non-secret bytes Makakoo wrote for its own entry (never user content).
    pub entry_bytes: String,
    pub entry_sha256: String,
    /// Exact separator/wrapper bytes inserted before `entry_bytes`.
    pub separator_before_bytes: String,
    /// Exact separator/wrapper bytes inserted after `entry_bytes`.
    pub separator_after_bytes: String,
    pub edit_kind: EditKind,
    /// For OpenCode JSON edits, whether Makakoo created the top-level
    /// `"instructions"` key (as opposed to appending to an existing array).
    pub created_instructions_key: bool,
    /// Whether the region before our inserted entry was empty at write time.
    pub anchor_before_empty: bool,
    /// Byte offset where `entry_bytes` started in the post-write document.
    pub entry_start_offset: usize,
    /// SHA-256 of the bytes before `entry_bytes` in the post-write document.
    pub prefix_sha256: String,
    /// SHA-256 of the bytes after `entry_bytes` in the post-write document.
    pub suffix_sha256: String,
    /// Short SHA-256 digests of non-empty trimmed lines (or sibling elements)
    /// that preceded our entry at write time, used to detect relocation without
    /// storing plaintext user content.
    pub prefix_line_digests: Vec<String>,
    /// For OpenCode JSON edits, the array index inside `instructions` where our
    /// entry was written.
    pub opencode_elem_index: Option<usize>,
    /// Short SHA-256 digests of top-level OpenCode JSON keys preceding
    /// `instructions` at write time.
    pub prefix_key_digests: Vec<String>,
    pub writer_version: String,
    pub written_at: String,
    pub state: LedgerEntryState,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PendingAction {
    Install,
    Update,
    Undo,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PendingOp {
    pub op_id: String,
    pub host: String,
    pub resolved_real_path: String,
    pub block_id: String,
    pub action: PendingAction,
    pub pre_write_file_sha256: Option<String>,
    pub target_post_write_file_sha256: Option<String>,
    pub entry_sha256: String,
    /// Validated sibling temporary path (`None` for unlink-only undo ops).
    pub tmp_path: Option<String>,
    pub started_at: String,
    /// Non-secret ledger entry to commit if an install/update crashed right
    /// after atomic rename. Never contains arbitrary user content.
    pub pending_entry: Option<LedgerEntry>,
}

impl MemoryInfectState {
    pub fn is_revoked(&self, host: &str) -> bool {
        self.revocations.contains_key(&host.to_ascii_lowercase())
    }

    pub fn set_revoked(&mut self, host: &str, reason: &str) {
        self.revocations.insert(
            host.to_ascii_lowercase(),
            RevocationRecord {
                revoked_at: Utc::now().to_rfc3339(),
                reason: reason.to_string(),
            },
        );
    }

    pub fn clear_revoked(&mut self, host: &str) -> bool {
        self.revocations
            .remove(&host.to_ascii_lowercase())
            .is_some()
    }

    pub fn find_entry(
        &self,
        host: &str,
        resolved_real_path: &str,
        block_id: &str,
    ) -> Option<&LedgerEntry> {
        let host_lc = host.to_ascii_lowercase();
        self.entries.iter().find(|e| {
            e.host == host_lc
                && e.resolved_real_path == resolved_real_path
                && e.block_id == block_id
        })
    }

    pub fn find_entry_for_host(&self, host: &str) -> Option<&LedgerEntry> {
        let host_lc = host.to_ascii_lowercase();
        self.entries.iter().find(|e| e.host == host_lc)
    }

    pub fn entries_for_host(&self, host: &str) -> Vec<&LedgerEntry> {
        let host_lc = host.to_ascii_lowercase();
        self.entries.iter().filter(|e| e.host == host_lc).collect()
    }

    pub fn pending_ops_for_host(&self, host: &str) -> Vec<&PendingOp> {
        let host_lc = host.to_ascii_lowercase();
        self.pending_ops
            .iter()
            .filter(|p| p.host == host_lc)
            .collect()
    }

    /// Find an OpenCode slot ledger entry at `resolved_real_path`, checking the
    /// current path-entry block ID first and falling back to the legacy CW-4.1
    /// tagged-prose block ID so migration and undo work seamlessly.
    pub fn find_opencode_slot_entry(&self, resolved_real_path: &str) -> Option<&LedgerEntry> {
        self.find_entry(
            "opencode",
            resolved_real_path,
            crate::infect::slots::MEMORY_OPENCODE_BLOCK_ID,
        )
        .or_else(|| {
            self.find_entry(
                "opencode",
                resolved_real_path,
                crate::infect::slots::MEMORY_OPENCODE_LEGACY_BLOCK_ID,
            )
        })
    }

    /// Return the host name if `resolved_real_path` is recorded in `entries` or
    /// `pending_ops` for any host other than `host`.
    pub fn find_other_host_recording(&self, host: &str, resolved_real_path: &str) -> Option<&str> {
        let host_lc = host.to_ascii_lowercase();
        if let Some(e) = self
            .entries
            .iter()
            .find(|e| e.host != host_lc && e.resolved_real_path == resolved_real_path)
        {
            return Some(e.host.as_str());
        }
        if let Some(p) = self
            .pending_ops
            .iter()
            .find(|p| p.host != host_lc && p.resolved_real_path == resolved_real_path)
        {
            return Some(p.host.as_str());
        }
        None
    }

    /// Return `true` if any slot ledger entry (excluding generated instruction
    /// file rows themselves) references `instruction_file_path` by exact string
    /// equality.
    pub fn any_host_references_instruction_file(&self, instruction_file_path: &str) -> bool {
        self.entries.iter().any(|e| {
            if e.block_id == crate::infect::slots::MEMORY_INSTRUCTIONS_FILE_BLOCK_ID {
                return false;
            }
            if let Ok(decoded) = serde_json::from_str::<String>(&e.entry_bytes) {
                if decoded == instruction_file_path {
                    return true;
                }
            }
            e.entry_bytes == instruction_file_path
        })
    }

    pub fn upsert_entry(&mut self, entry: LedgerEntry) {
        if let Some(slot) = self.entries.iter_mut().find(|e| {
            e.host == entry.host
                && e.resolved_real_path == entry.resolved_real_path
                && e.block_id == entry.block_id
        }) {
            *slot = entry;
        } else {
            self.entries.push(entry);
        }
    }

    pub fn remove_entry(&mut self, host: &str, resolved_real_path: &str, block_id: &str) -> bool {
        let host_lc = host.to_ascii_lowercase();
        let before = self.entries.len();
        self.entries.retain(|e| {
            !(e.host == host_lc
                && e.resolved_real_path == resolved_real_path
                && e.block_id == block_id)
        });
        self.entries.len() != before
    }

    pub fn mark_entry_conflict(&mut self, host: &str, resolved_real_path: &str, block_id: &str) {
        let host_lc = host.to_ascii_lowercase();
        if let Some(slot) = self.entries.iter_mut().find(|e| {
            e.host == host_lc
                && e.resolved_real_path == resolved_real_path
                && e.block_id == block_id
        }) {
            slot.state = LedgerEntryState::Conflict;
        }
    }

    pub fn pending_op_for(&self, host: &str, resolved_real_path: &str) -> Option<&PendingOp> {
        let host_lc = host.to_ascii_lowercase();
        self.pending_ops
            .iter()
            .find(|p| p.host == host_lc && p.resolved_real_path == resolved_real_path)
    }

    pub fn set_pending_op(&mut self, op: PendingOp) {
        self.pending_ops
            .retain(|p| !(p.host == op.host && p.resolved_real_path == op.resolved_real_path));
        self.pending_ops.push(op);
    }

    pub fn clear_pending_op(&mut self, op_id: &str) {
        self.pending_ops.retain(|p| p.op_id != op_id);
    }

    pub fn revoked_host_set(&self) -> BTreeSet<String> {
        self.revocations.keys().cloned().collect()
    }
}

/// Resolve `$XDG_STATE_HOME` from the process environment only when `home`
/// matches the process's own `$HOME` (preventing hermetic unit tests using a
/// temporary `home` from inheriting the developer's host `XDG_STATE_HOME`).
pub fn process_xdg_state_home_for_home(home: &Path) -> Option<PathBuf> {
    let proc_home = dirs::home_dir()?;
    if proc_home != home {
        return None;
    }
    std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Canonical HOME-scoped state directory: `${XDG_STATE_HOME:-$HOME/.local/state}/makakoo`.
pub fn state_dir_path(home: &Path, xdg_state_home: Option<&Path>) -> PathBuf {
    xdg_state_base(home, xdg_state_home).join(STATE_SUBDIR)
}

/// Canonical HOME-scoped state file: `${XDG_STATE_HOME:-$HOME/.local/state}/makakoo/memory-infect.json`.
pub fn state_file_path(home: &Path, xdg_state_home: Option<&Path>) -> PathBuf {
    state_dir_path(home, xdg_state_home).join(STATE_FILENAME)
}

/// Classify a state load failure into a stable machine-readable error code for
/// `makakoo infect --verify --json`'s error envelope.
pub fn classify_state_error_code(err: &anyhow::Error) -> &'static str {
    let msg = format!("{err:#}");
    let lower = msg.to_ascii_lowercase();
    if lower.contains("failed to open")
        || lower.contains("failed to read")
        || lower.contains("failed to fstat")
        || lower.contains("cannot inspect state file")
        || lower.contains("permission denied")
    {
        "state-unreadable"
    } else {
        "state-malformed"
    }
}

/// Strictly validate a parsed v1 `MemoryInfectState`.
fn validate_state(state: &MemoryInfectState, path: &Path) -> Result<()> {
    if state.schema_version != STATE_SCHEMA_VERSION {
        bail!(
            "unsupported memory-infect state schemaVersion {} (expected {}) in {}",
            state.schema_version,
            STATE_SCHEMA_VERSION,
            path.display()
        );
    }
    for (host, rec) in &state.revocations {
        if host.trim().is_empty() {
            bail!(
                "invalid memory-infect state in {}: empty revocation host key",
                path.display()
            );
        }
        if rec.revoked_at.trim().is_empty() || rec.reason.trim().is_empty() {
            bail!(
                "invalid memory-infect state in {}: incomplete revocation record for '{}'",
                path.display(),
                host
            );
        }
    }
    for entry in &state.entries {
        validate_ledger_entry(entry, path)?;
    }
    for op in &state.pending_ops {
        if op.op_id.trim().is_empty()
            || op.host.trim().is_empty()
            || op.resolved_real_path.trim().is_empty()
            || op.block_id.trim().is_empty()
            || op.entry_sha256.trim().is_empty()
            || op.started_at.trim().is_empty()
        {
            bail!(
                "invalid memory-infect state in {}: incomplete pendingOp record",
                path.display()
            );
        }
        if let Some(ref pe) = op.pending_entry {
            validate_ledger_entry(pe, path)?;
        }
    }
    Ok(())
}

fn validate_ledger_entry(entry: &LedgerEntry, path: &Path) -> Result<()> {
    if entry.host.trim().is_empty()
        || entry.resolved_real_path.trim().is_empty()
        || entry.block_id.trim().is_empty()
        || entry.post_write_file_sha256.trim().is_empty()
        || entry.entry_sha256.trim().is_empty()
        || entry.prefix_sha256.trim().is_empty()
        || entry.suffix_sha256.trim().is_empty()
        || entry.writer_version.trim().is_empty()
        || entry.written_at.trim().is_empty()
    {
        bail!(
            "invalid memory-infect state in {}: incomplete ledger entry",
            path.display()
        );
    }
    Ok(())
}

/// Read-only load of `${XDG_STATE_HOME:-$HOME/.local/state}/makakoo/memory-infect.json`.
///
/// Never creates directories or files. Returns default empty state iff the file
/// does not exist. Fails closed on symlinks, non-regular files, unreadable
/// files, malformed JSON, missing/mistyped v1 fields, or unknown `schemaVersion`.
pub fn load_state_readonly(
    home: &Path,
    xdg_state_home: Option<&Path>,
) -> Result<MemoryInfectState> {
    let path = state_file_path(home, xdg_state_home);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("refusing symlinked state file {}", path.display());
            }
            if !meta.file_type().is_file() {
                bail!("refusing non-regular state file {}", path.display());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MemoryInfectState::default());
        }
        Err(e) => bail!("cannot inspect state file {}: {e}", path.display()),
    }

    let bytes = read_regular_file_bytes(&path)?;

    // Pre-check raw JSON value so `schemaVersion` type/version errors are clear
    // and never coerced from booleans or floats.
    let raw_val: serde_json::Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("malformed memory-infect state file {}", path.display()))?;
    let Some(obj) = raw_val.as_object() else {
        bail!(
            "malformed memory-infect state file {}: root must be a JSON object",
            path.display()
        );
    };
    match obj.get("schemaVersion") {
        Some(v) if v.as_u64() == Some(STATE_SCHEMA_VERSION as u64) => {}
        Some(v) if v.is_u64() || v.is_i64() => {
            bail!(
                "unsupported memory-infect state schemaVersion {} (expected {}) in {}",
                v,
                STATE_SCHEMA_VERSION,
                path.display()
            );
        }
        Some(v) => {
            bail!(
                "invalid memory-infect state schemaVersion {} (expected integer {}) in {}",
                v,
                STATE_SCHEMA_VERSION,
                path.display()
            );
        }
        None => {
            bail!(
                "incomplete memory-infect state file {}: missing required field 'schemaVersion'",
                path.display()
            );
        }
    }

    let state: MemoryInfectState = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "malformed or incomplete memory-infect state file {}",
            path.display()
        )
    })?;
    validate_state(&state, &path)?;
    Ok(state)
}

/// Convenience wrapper for callers that only hold `home` (honors `XDG_STATE_HOME`
/// when `home` matches process `$HOME`).
pub fn load_state_readonly_for_home(home: &Path) -> Result<MemoryInfectState> {
    let xdg = process_xdg_state_home_for_home(home);
    load_state_readonly(home, xdg.as_deref())
}

/// Load the set of revoked host identifiers (lowercased) from the HOME-scoped state file.
///
/// Returns an empty set when no state file exists; fails closed if the state
/// file exists but is corrupt, incomplete, mistyped, unreadable, or uses an
/// unsupported schema version.
pub fn load_revoked_hosts(home: &Path, xdg_state_home: Option<&Path>) -> Result<BTreeSet<String>> {
    Ok(load_state_readonly(home, xdg_state_home)?.revoked_host_set())
}

/// Convenience wrapper for callers that only hold `home`.
pub fn load_revoked_hosts_for_home(home: &Path) -> Result<BTreeSet<String>> {
    let xdg = process_xdg_state_home_for_home(home);
    load_revoked_hosts(home, xdg.as_deref())
}

/// Atomically mutate and persist
/// `${XDG_STATE_HOME:-$HOME/.local/state}/makakoo/memory-infect.json`
/// (mode `0600`) under the shared per-file lock.
pub fn mutate_state<F, R>(home: &Path, xdg_state_home: Option<&Path>, f: F) -> Result<R>
where
    F: FnOnce(&mut MemoryInfectState) -> Result<R>,
{
    let state_dir = state_dir_path(home, xdg_state_home);
    ensure_private_dir(&state_dir)?;
    let canon_dir = fs::canonicalize(&state_dir)
        .with_context(|| format!("cannot canonicalize state dir {}", state_dir.display()))?;
    let canon_state_path = canon_dir.join(STATE_FILENAME);
    let _lock = ConfigFileLock::acquire_for_path(home, xdg_state_home, &canon_state_path)?;
    let mut state = load_state_readonly(home, xdg_state_home)?;
    let result = f(&mut state)?;
    validate_state(&state, &canon_state_path)?;
    save_state_unlocked(home, xdg_state_home, &state)?;
    Ok(result)
}

fn save_state_unlocked(
    home: &Path,
    xdg_state_home: Option<&Path>,
    state: &MemoryInfectState,
) -> Result<()> {
    let state_dir = state_dir_path(home, xdg_state_home);
    ensure_private_dir(&state_dir)?;
    let path = state_file_path(home, xdg_state_home);
    let mut bytes =
        serde_json::to_vec_pretty(state).context("failed to serialize memory-infect state")?;
    bytes.push(b'\n');
    atomic_write_bytes(&path, &bytes, 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn missing_state_loads_empty_without_creating_files() {
        let tmp = TempDir::new().unwrap();
        let state = load_state_readonly(tmp.path(), None).unwrap();
        assert_eq!(state.schema_version, STATE_SCHEMA_VERSION);
        assert!(state.revocations.is_empty());
        assert!(state.entries.is_empty());
        assert!(!tmp.path().join(".local").exists());
    }

    #[test]
    fn mutate_state_writes_mode_0600_under_home_xdg_state_and_round_trips() {
        let tmp = TempDir::new().unwrap();
        mutate_state(tmp.path(), None, |s| {
            s.set_revoked("Codex", "uninfect-memory-only");
            Ok(())
        })
        .unwrap();

        let dir = state_dir_path(tmp.path(), None);
        let path = state_file_path(tmp.path(), None);
        assert!(path.starts_with(tmp.path().join(".local/state/makakoo")));
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "state dir must be 0700");
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "state file must be 0600");
        }

        let reloaded = load_state_readonly(tmp.path(), None).unwrap();
        assert!(reloaded.is_revoked("codex"));
        assert!(!reloaded.is_revoked("claude"));
    }

    #[test]
    fn strict_v1_rejects_incomplete_mistyped_bool_and_unknown_schema_versions() {
        let tmp = TempDir::new().unwrap();
        let path = state_file_path(tmp.path(), None);
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        let bad_cases = [
            // Codex P1 #5 minimal cases:
            r#"{"schemaVersion": 1}"#,
            r#"{"schemaVersion": true, "entries": "bad"}"#,
            r#"{"schemaVersion": true, "revocations": {}, "entries": [], "pendingOps": []}"#,
            r#"{"schemaVersion": 1, "revocations": {}, "entries": "bad", "pendingOps": []}"#,
            r#"{"schemaVersion": 1, "revocations": {"claude": "bad"}, "entries": [], "pendingOps": []}"#,
            r#"{"schemaVersion": 1, "revocations": {}, "entries": []}"#,
            r#"{"schemaVersion": 1, "revocations": {}, "entries": [], "pendingOps": [], "extra": 1}"#,
            r#"{"schemaVersion": 99, "revocations": {}, "entries": [], "pendingOps": []}"#,
            r#"{broken json"#,
            r#"[]"#,
        ];

        for raw in bad_cases {
            fs::write(&path, raw).unwrap();
            assert!(
                load_state_readonly(tmp.path(), None).is_err(),
                "expected strict v1 validation failure for: {raw}"
            );
        }
    }
}
