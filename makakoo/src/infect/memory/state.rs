//! Durable memory-only infect state: revocations, ownership ledger, and
//! hash-only crash-recovery pending ops.
//!
//! Stored at `$MAKAKOO_HOME/state/memory-infect.json` (mode `0600`, atomic
//! write). Never stores arbitrary user config content — only hashes and the
//! exact non-secret entry/separator bytes written by Makakoo.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::lock::ResolvedFileLock;
use super::safe_fs::{atomic_write_bytes, ensure_private_dir, read_regular_file_bytes};

pub const STATE_SCHEMA_VERSION: u32 = 1;
pub const WRITER_VERSION: &str = "1";
pub const STATE_FILENAME: &str = "memory-infect.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryInfectState {
    pub schema_version: u32,
    #[serde(default)]
    pub revocations: BTreeMap<String, RevocationRecord>,
    #[serde(default)]
    pub entries: Vec<LedgerEntry>,
    #[serde(default)]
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
#[serde(rename_all = "camelCase")]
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
#[serde(rename_all = "camelCase")]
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
    #[serde(default)]
    pub created_instructions_key: bool,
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
#[serde(rename_all = "camelCase")]
pub struct PendingOp {
    pub op_id: String,
    pub host: String,
    pub resolved_real_path: String,
    pub block_id: String,
    pub action: PendingAction,
    pub pre_write_file_sha256: Option<String>,
    pub target_post_write_file_sha256: Option<String>,
    pub entry_sha256: String,
    pub tmp_path: String,
    pub started_at: String,
    /// Non-secret ledger entry to commit if an install/update crashed right
    /// after atomic rename. Never contains arbitrary user content.
    #[serde(default)]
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
        self.revocations.remove(&host.to_ascii_lowercase()).is_some()
    }

    pub fn find_entry(&self, host: &str, resolved_real_path: &str, block_id: &str) -> Option<&LedgerEntry> {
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
        self.pending_ops.retain(|p| {
            !(p.host == op.host && p.resolved_real_path == op.resolved_real_path)
        });
        self.pending_ops.push(op);
    }

    pub fn clear_pending_op(&mut self, op_id: &str) {
        self.pending_ops.retain(|p| p.op_id != op_id);
    }

    pub fn revoked_host_set(&self) -> BTreeSet<String> {
        self.revocations.keys().cloned().collect()
    }
}

/// Canonical path to the memory-infect state file under `makakoo_home`.
pub fn state_file_path(makakoo_home: &Path) -> PathBuf {
    makakoo_home.join("state").join(STATE_FILENAME)
}

/// Read-only load of `$MAKAKOO_HOME/state/memory-infect.json`.
///
/// Never creates directories or files. Returns default empty state if the file
/// does not exist. Fails closed on symlinks, non-regular files, malformed JSON,
/// or unknown `schemaVersion`.
pub fn load_state_readonly(makakoo_home: &Path) -> Result<MemoryInfectState> {
    let path = state_file_path(makakoo_home);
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
    let state: MemoryInfectState = serde_json::from_slice(&bytes)
        .with_context(|| format!("malformed memory-infect state file {}", path.display()))?;
    if state.schema_version != STATE_SCHEMA_VERSION {
        bail!(
            "unsupported memory-infect state schemaVersion {} (expected {}) in {}",
            state.schema_version,
            STATE_SCHEMA_VERSION,
            path.display()
        );
    }
    Ok(state)
}

/// Load the set of revoked host identifiers (lowercased) from `makakoo_home`.
///
/// Returns an empty set when no state file exists; fails closed if the state
/// file exists but is corrupt or uses an unsupported schema version.
pub fn load_revoked_hosts(makakoo_home: &Path) -> Result<BTreeSet<String>> {
    Ok(load_state_readonly(makakoo_home)?.revoked_host_set())
}

/// Atomically mutate and persist `$MAKAKOO_HOME/state/memory-infect.json`
/// (mode `0600`) under the state lock.
pub fn mutate_state<F, R>(makakoo_home: &Path, f: F) -> Result<R>
where
    F: FnOnce(&mut MemoryInfectState) -> Result<R>,
{
    let state_dir = makakoo_home.join("state");
    ensure_private_dir(&state_dir)?;
    let _lock = ResolvedFileLock::acquire_for_state(makakoo_home)?;
    let mut state = load_state_readonly(makakoo_home)?;
    let result = f(&mut state)?;
    save_state_unlocked(makakoo_home, &state)?;
    Ok(result)
}

fn save_state_unlocked(makakoo_home: &Path, state: &MemoryInfectState) -> Result<()> {
    let state_dir = makakoo_home.join("state");
    ensure_private_dir(&state_dir)?;
    let path = state_file_path(makakoo_home);
    let mut bytes = serde_json::to_vec_pretty(state)
        .context("failed to serialize memory-infect state")?;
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
        let state = load_state_readonly(tmp.path()).unwrap();
        assert_eq!(state.schema_version, STATE_SCHEMA_VERSION);
        assert!(state.revocations.is_empty());
        assert!(state.entries.is_empty());
        assert!(!tmp.path().join("state").exists());
    }

    #[test]
    fn mutate_state_writes_mode_0600_and_round_trips() {
        let tmp = TempDir::new().unwrap();
        mutate_state(tmp.path(), |s| {
            s.set_revoked("Codex", "uninfect-memory-only");
            Ok(())
        })
        .unwrap();

        let path = state_file_path(tmp.path());
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "state file must be 0600");
        }

        let reloaded = load_state_readonly(tmp.path()).unwrap();
        assert!(reloaded.is_revoked("codex"));
        assert!(!reloaded.is_revoked("claude"));
    }

    #[test]
    fn unknown_newer_schema_version_fails_closed() {
        let tmp = TempDir::new().unwrap();
        let path = state_file_path(tmp.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"schemaVersion": 99, "revocations": {}}"#).unwrap();

        let err = load_state_readonly(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("schemaVersion 99"));
    }

    #[test]
    fn malformed_state_json_fails_closed() {
        let tmp = TempDir::new().unwrap();
        let path = state_file_path(tmp.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{broken json").unwrap();

        let err = load_state_readonly(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("malformed"));
    }
}
