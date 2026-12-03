//! Confined, host-scoped, memory-only infect / uninfect / verify engine
//! (Sprint CW-4.1, Spec 21 §4.3–§4.4, CW-0.3 §3).
//!
//! Guarantees:
//! - Touches ONLY the named host's memory pointer slot inside its own approved
//!   roots (no persona, no GYM hooks, no skill/memory symlinks, no extension
//!   hosts, no MCP configs, no orphan cleanup).
//! - Absent hosts and unnamed hosts are never touched or created.
//! - Durable revocations and ownership ledger live in a HOME-scoped directory
//!   independent of `MAKAKOO_HOME`:
//!   `${XDG_STATE_HOME:-$HOME/.local/state}/makakoo/memory-infect.json`
//!   (dir `0700`, file `0600`, strict v1 schema, fail-closed).
//! - Per-file locking uses the shared tool-neutral v1 lock protocol under
//!   `${XDG_STATE_HOME:-$HOME/.local/state}/agent-config-locks/`.
//! - Write-ahead `pendingOp` crash recovery (recorded BEFORE staging), validated
//!   sibling temp paths, pre-commit `(dev, ino)` + hash + realpath verification,
//!   and exact separator/relocation-aware surgical undo.

pub mod safe_fs;
pub mod span;
pub mod state;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use chrono::Utc;
use serde::Serialize;

use crate::infect::config_lock::ConfigFileLock;
use crate::infect::pointer::{
    extract_memory_paths_from_pointer, memory_instructions_path, memory_only_read_paths,
    render_memory_only_pointer_body_for_paths,
};
use crate::infect::slots::{
    SlotFormat, CODEX_UNSUPPORTED_REASON, MEMORY_INSTRUCTIONS_FILE_BLOCK_ID,
    MEMORY_OPENCODE_BLOCK_ID, MEMORY_OPENCODE_LEGACY_BLOCK_ID,
};

use safe_fs::{
    canonicalize_best_effort, canonicalize_existing_prefix, commit_atomic_rename_verified,
    commit_unlink_verified, next_sibling_tmp_path, read_regular_file_bytes,
    read_regular_file_with_identity, resolve_safe_target, safe_unlink_pending_tmp, sha256_hex,
    stage_atomic_temp_file, validate_pending_tmp_path, FileIdentity, MemoryHost, PathEnv,
    PreCommitExpectation, SafeTarget, VerifySlotFormat,
};
use span::{
    decode_opencode_entry_string, detect_markdown_relocation, detect_opencode_in_place_tamper,
    detect_opencode_relocation, inspect_markdown, inspect_opencode_json,
    inspect_opencode_json_with_targets, plan_markdown_insert, plan_markdown_replace,
    plan_markdown_undo, plan_opencode_insert, plan_opencode_replace, plan_opencode_undo,
    render_memory_markdown_entry, AnchorSnapshot, UndoPlan,
};
use state::{
    load_state_readonly, mutate_state, EditKind, LedgerEntry, LedgerEntryState, MemoryInfectState,
    PendingAction, PendingOp, WRITER_VERSION,
};

static OP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Controls whether a successful memory-only infect write may clear an existing
/// revocation for the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevocationPolicy {
    /// Explicit user invocation (`makakoo infect --memory-only --host X`).
    ExplicitUserOptIn,
    /// Non-explicit / automated repair path: never clears revocation.
    PreserveRevocation,
}

/// Optional deterministic fault/race hooks for unit tests (never timing-based).
#[derive(Default)]
pub struct OperationHooks<'a> {
    /// Invoked right after acquiring the per-file lock and before re-resolving
    /// the slot target inside the lock.
    pub after_lock_before_reresolve: Option<&'a dyn Fn(&Path)>,
    /// Invoked under the lock immediately before the pre-commit recheck and
    /// atomic rename or unlink.
    pub before_commit: Option<&'a dyn Fn(&Path)>,
    /// Simulate a crash right after writing the write-ahead `pendingOp` and
    /// before staging the temporary file.
    pub abort_before_stage: bool,
    /// Simulate a crash right after atomic rename/unlink and before committing
    /// the post-write ledger state.
    pub abort_after_rename: bool,
    /// Simulate a post-commit ledger mutation failure.
    pub fail_post_commit_state: bool,
}

/// Parse and deduplicate `--host` CLI arguments, preserving order.
/// Rejects empty lists and unsupported host names.
pub fn parse_hosts(raw: &[String]) -> Result<Vec<MemoryHost>> {
    if raw.is_empty() {
        bail!(
            "--memory-only requires at least one --host <id> (supported: codex, claude, gemini, opencode)"
        );
    }
    let mut out = Vec::new();
    for item in raw {
        let Some(host) = MemoryHost::parse(item) else {
            bail!(
                "unsupported --host '{}' for --memory-only (supported: codex, claude, gemini, opencode)",
                item
            );
        };
        if !out.contains(&host) {
            out.push(host);
        }
    }
    Ok(out)
}

/// Compute the set of canonical destination slot paths owned by any host in
/// `revoked_hosts`. Used by global/custom/MCP writers so revocation blocks by
/// resolved destination identity, not merely by host name.
pub fn revoked_destination_paths(env: &PathEnv, revoked_hosts: &BTreeSet<String>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for &host in MemoryHost::ALL {
        if !revoked_hosts.contains(host.as_str()) {
            continue;
        }
        let slot = host.resolve_slot_path(env);
        if let Ok(canon) = canonicalize_existing_prefix(&slot) {
            paths.push(canon);
        }
        // Also cover Codex's legacy orphan slot and default slot when CODEX_HOME is set.
        if host == MemoryHost::Codex {
            let orphan = env.home.join(".codex").join("instructions.md");
            if let Ok(canon) = canonicalize_existing_prefix(&orphan) {
                paths.push(canon);
            }
        }
        // Also cover default dotdir slots in case env overrides differ from global writer paths.
        let default_slot = match host {
            MemoryHost::Codex => env.home.join("AGENTS.md"),
            MemoryHost::Claude => env.home.join(".claude").join("CLAUDE.md"),
            MemoryHost::Gemini => env.home.join(".gemini").join("GEMINI.md"),
            MemoryHost::OpenCode => env
                .home
                .join(".config")
                .join("opencode")
                .join("opencode.json"),
        };
        if let Ok(canon) = canonicalize_existing_prefix(&default_slot) {
            if !paths.contains(&canon) {
                paths.push(canon);
            }
        }
    }
    paths
}

/// Check whether writing to `(slot_name, target_path)` is blocked by a durable
/// revocation (matching either host name OR resolved destination real path).
pub fn is_write_revoked(env: &PathEnv, slot_name: &str, target_path: &Path) -> Result<bool> {
    let state = state::load_state_readonly(&env.home, env.xdg_state_home())?;
    let revoked = state.revoked_host_set();
    if revoked.is_empty() {
        return Ok(false);
    }
    if revoked.contains(&slot_name.to_ascii_lowercase()) {
        return Ok(true);
    }
    let resolved_target = canonicalize_existing_prefix(target_path)?;
    let mut blocked_paths = revoked_destination_paths(env, &revoked);
    for entry in &state.entries {
        if revoked.contains(&entry.host) {
            let p = PathBuf::from(&entry.resolved_real_path);
            if !blocked_paths.contains(&p) {
                blocked_paths.push(p);
            }
        }
    }
    Ok(blocked_paths.iter().any(|p| p == &resolved_target))
}

/// Refuse an infect/repair/verify target when the locked resolved destination
/// equals another supported host's resolved slot OR any recorded destination of
/// another host in the ownership ledger / pendingOps (Triage #5, Codex P1-5).
fn check_not_shared_with_other_host(
    env: &PathEnv,
    host: MemoryHost,
    locked_real_path: &Path,
    state: &MemoryInfectState,
) -> Result<()> {
    for &other in MemoryHost::ALL {
        if other == host {
            continue;
        }
        for candidate in [other.resolve_slot_path(env), other.default_slot_path(env)] {
            let resolved =
                fs::canonicalize(&candidate).or_else(|_| canonicalize_existing_prefix(&candidate));
            if let Ok(other_real) = resolved {
                if other_real == locked_real_path {
                    bail!(
                        "refusing shared destination {}: equals {}'s resolved slot",
                        locked_real_path.display(),
                        other.as_str()
                    );
                }
            }
        }
    }
    let locked_str = locked_real_path.to_string_lossy();
    if let Some(other_host) = state.find_other_host_recording(host.as_str(), &locked_str) {
        bail!(
            "refusing shared destination {}: already recorded for host {}",
            locked_real_path.display(),
            other_host
        );
    }
    Ok(())
}

/// Canonicalize each of the three shared-memory directories independently
/// (handles symlinked `data`, `Brain`, or leaf directories; Triage #9).
pub fn resolved_memory_path_bufs(makakoo_home: &Path) -> Vec<PathBuf> {
    let base = canonicalize_best_effort(makakoo_home);
    memory_only_read_paths(&base)
        .into_iter()
        .map(|p| canonicalize_best_effort(&p))
        .collect()
}

/// Render the persona-free memory-only pointer body rooted in the canonicalized
/// shared-memory directories for `env`.
fn render_memory_only_pointer_body_for_env(env: &PathEnv) -> String {
    let paths = resolved_memory_path_bufs(&env.makakoo_home);
    render_memory_only_pointer_body_for_paths(&paths[0], &paths[1], &paths[2])
}

/// Best-effort canonical absolute path of the generated OpenCode instruction
/// file (`$MAKAKOO_HOME/bootstrap/memory-instructions.md`).
pub fn resolved_memory_instructions_path(env: &PathEnv) -> PathBuf {
    let base = canonicalize_best_effort(&env.makakoo_home);
    canonicalize_best_effort(&memory_instructions_path(&base))
}

// ───────────────────────────────────────────────────────────────────────────
// Result types + formatting
// ───────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryInfectOutcome {
    Installed,
    Updated,
    Unchanged,
    DryRun,
    Absent,
    Unsupported(String),
    Conflict(String),
    Refused(String),
}

#[derive(Debug, Clone)]
pub struct MemoryInfectHostResult {
    pub host: MemoryHost,
    pub path: PathBuf,
    pub outcome: MemoryInfectOutcome,
}

#[derive(Debug, Clone)]
pub struct MemoryInfectReport {
    pub results: Vec<MemoryInfectHostResult>,
    pub dry_run: bool,
    pub repair_only: bool,
}

impl MemoryInfectReport {
    pub fn has_failures(&self) -> bool {
        self.results.iter().any(|r| {
            matches!(
                r.outcome,
                MemoryInfectOutcome::Unsupported(_)
                    | MemoryInfectOutcome::Conflict(_)
                    | MemoryInfectOutcome::Refused(_)
            )
        })
    }

    pub fn human_summary(&self) -> String {
        let mut out = format!(
            "makakoo infect --memory-only{} — {} host(s){}\n",
            if self.repair_only { " --repair" } else { "" },
            self.results.len(),
            if self.dry_run { " [dry-run]" } else { "" }
        );
        for r in &self.results {
            let (tag, detail) = match &r.outcome {
                MemoryInfectOutcome::Installed => ("installed", None),
                MemoryInfectOutcome::Updated => ("updated", None),
                MemoryInfectOutcome::Unchanged => ("unchanged", None),
                MemoryInfectOutcome::DryRun => ("would-write", None),
                MemoryInfectOutcome::Absent => ("absent", Some("host not installed; skipped")),
                MemoryInfectOutcome::Unsupported(m) => ("unsupported", Some(m.as_str())),
                MemoryInfectOutcome::Conflict(m) => ("conflict", Some(m.as_str())),
                MemoryInfectOutcome::Refused(m) => ("refused", Some(m.as_str())),
            };
            out.push_str(&format!(
                "  {:<10} {:<12} {}\n",
                r.host.as_str(),
                tag,
                r.path.display()
            ));
            if let Some(msg) = detail {
                out.push_str(&format!("    ! {msg}\n"));
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryUninfectOutcome {
    Removed,
    AlreadyAbsent,
    NotOwned,
    DryRun,
    Conflict(String),
    Refused(String),
}

#[derive(Debug, Clone)]
pub struct MemoryUninfectHostResult {
    pub host: MemoryHost,
    pub path: PathBuf,
    pub revoked: bool,
    pub residual_wiring: Vec<String>,
    pub outcome: MemoryUninfectOutcome,
}

#[derive(Debug, Clone)]
pub struct MemoryUninfectReport {
    pub results: Vec<MemoryUninfectHostResult>,
    pub dry_run: bool,
}

impl MemoryUninfectReport {
    pub fn has_failures(&self) -> bool {
        self.results.iter().any(|r| {
            matches!(
                r.outcome,
                MemoryUninfectOutcome::Conflict(_) | MemoryUninfectOutcome::Refused(_)
            )
        })
    }

    pub fn human_summary(&self) -> String {
        let mut out = format!(
            "makakoo uninfect --memory-only — {} host(s){}\n",
            self.results.len(),
            if self.dry_run { " [dry-run]" } else { "" }
        );
        for r in &self.results {
            let (tag, detail) = match &r.outcome {
                MemoryUninfectOutcome::Removed => ("removed", None),
                MemoryUninfectOutcome::AlreadyAbsent => ("already-absent", None),
                MemoryUninfectOutcome::NotOwned => (
                    "not-owned",
                    Some("unmanaged block left untouched; host revoked"),
                ),
                MemoryUninfectOutcome::DryRun => ("would-remove", None),
                MemoryUninfectOutcome::Conflict(m) => ("conflict", Some(m.as_str())),
                MemoryUninfectOutcome::Refused(m) => ("refused", Some(m.as_str())),
            };
            let rev_note = if r.revoked { " [revoked]" } else { "" };
            out.push_str(&format!(
                "  {:<10} {:<14} {}{}\n",
                r.host.as_str(),
                tag,
                r.path.display(),
                rev_note
            ));
            if let Some(msg) = detail {
                out.push_str(&format!("    ! {msg}\n"));
            }
            if !r.residual_wiring.is_empty() {
                out.push_str(&format!(
                    "    ~ residual wiring (untouched): {}\n",
                    r.residual_wiring.join(", ")
                ));
            }
        }
        out
    }
}

/// Canonical per-host verification state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerifyStatus {
    Configured,
    Missing,
    Conflict,
    NotOwned,
    RevokedBlockPresent,
    Revoked,
    Refused,
    Unsupported,
}

impl VerifyStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            VerifyStatus::Configured => "configured",
            VerifyStatus::Missing => "missing",
            VerifyStatus::Conflict => "conflict",
            VerifyStatus::NotOwned => "not-owned",
            VerifyStatus::RevokedBlockPresent => "revoked-block-present",
            VerifyStatus::Revoked => "revoked",
            VerifyStatus::Refused => "refused",
            VerifyStatus::Unsupported => "unsupported",
        }
    }
}

/// Public documented per-host schema emitted by
/// `makakoo infect --memory-only --verify --json`.
///
/// Every serialized field is part of the stable public contract; internal
/// display helpers (`path`, `revoked`) are `#[serde(skip)]`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryVerifyHostResult {
    pub host: String,
    pub status: VerifyStatus,
    /// Resolved real path of the host's target slot file (best-effort resolved
    /// path when the target itself is refused or unsupported).
    pub slot_path: String,
    /// Slot serialization format (`markdown` or `opencode-json`).
    pub format: VerifySlotFormat,
    /// Stable owned entry identifier (`block:makakoo:infect-memory` for Markdown,
    /// `/instructions[makakoo:memory-instructions]` for OpenCode).
    pub entry: String,
    /// Persona-free generated instruction file referenced by OpenCode
    /// (`$MAKAKOO_HOME/bootstrap/memory-instructions.md`), or `null` for Markdown hosts.
    pub instruction_file: Option<String>,
    /// `true` iff `status == "configured"` and the installed pointer matches the
    /// currently desired pointer for active `MAKAKOO_HOME`.
    pub up_to_date: bool,
    /// Canonicalized currently-proposed shared-memory directories under active `MAKAKOO_HOME`.
    pub memory_paths: Vec<String>,
    /// Canonicalized shared-memory directories the installed pointer currently points at
    /// (`null` when not configured).
    pub installed_memory_paths: Option<Vec<String>>,
    /// Canonicalized paths that are NOT erased by `makakoo uninfect --memory-only`.
    pub persists_after_disconnect: Vec<String>,
    /// `true` when an owned CW-4.1 block/entry exists on disk (e.g. a previously
    /// owned Codex block on an `unsupported` host, or an OpenCode CW-4.1 inline
    /// prose entry pending migration).
    pub legacy_block_present: bool,
    /// Unmanaged legacy wiring left untouched by revocation.
    pub residual_wiring: Vec<String>,
    /// Machine/human reason when not clean & up-to-date (e.g.
    /// `codex-global-slot-not-loaded` for Codex under D15), or `null`.
    pub reason: Option<String>,
    #[serde(skip)]
    pub path: String,
    #[serde(skip)]
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryVerifyReport {
    pub schema_version: u32,
    pub mode: &'static str,
    pub clean: bool,
    pub hosts: Vec<MemoryVerifyHostResult>,
}

/// Documented JSON error envelope emitted by `--verify --json` on exit code 2
/// when ownership/revocation state is unreadable or malformed (Triage #8).
#[derive(Debug, Clone, Serialize)]
pub struct VerifyJsonErrorBody {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyJsonErrorEnvelope {
    pub error: VerifyJsonErrorBody,
}

impl VerifyJsonErrorEnvelope {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            error: VerifyJsonErrorBody {
                code,
                message: message.into(),
            },
        }
    }
}

impl MemoryVerifyReport {
    pub fn human_summary(&self) -> String {
        let mut out = format!(
            "makakoo infect --memory-only --verify — {} host(s)\n",
            self.hosts.len()
        );
        for h in &self.hosts {
            let rev_note = if h.revoked { " [revoked]" } else { "" };
            out.push_str(&format!(
                "  {:<10} {:<22} {}{}\n",
                h.host,
                h.status.as_str(),
                h.path,
                rev_note
            ));
            if let Some(reason) = &h.reason {
                out.push_str(&format!("    ! {reason}\n"));
            }
            if !h.residual_wiring.is_empty() {
                out.push_str(&format!(
                    "    ~ residual wiring: {}\n",
                    h.residual_wiring.join(", ")
                ));
            }
        }
        out
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 1. Confined memory-only infect & repair-only operation
// ───────────────────────────────────────────────────────────────────────────

pub fn infect_memory_only(
    env: &PathEnv,
    hosts: &[MemoryHost],
    dry_run: bool,
) -> Result<MemoryInfectReport> {
    infect_memory_only_with_hooks(
        env,
        hosts,
        dry_run,
        RevocationPolicy::ExplicitUserOptIn,
        &OperationHooks::default(),
    )
}

pub fn infect_memory_only_with_hooks(
    env: &PathEnv,
    hosts: &[MemoryHost],
    dry_run: bool,
    policy: RevocationPolicy,
    hooks: &OperationHooks<'_>,
) -> Result<MemoryInfectReport> {
    // Fail closed immediately if existing HOME-scoped state file is corrupt / unsupported.
    let _ = load_state_readonly(&env.home, env.xdg_state_home())?;

    let mut results = Vec::with_capacity(hosts.len());
    for &host in hosts {
        results.push(infect_one_host(env, host, dry_run, false, policy, hooks));
    }
    Ok(MemoryInfectReport {
        results,
        dry_run,
        repair_only: false,
    })
}

/// Consent-checking repair-only operation used by every automated repair path
/// (watchdog, global heal; Triage #2, Codex P1-2).
///
/// Rewrites a block ONLY when an unrevoked ledger row exists for the exact
/// `(host, resolved_real_path, entry)` checked under the per-file lock.
/// Never clears revocation, never installs into a destination without a ledger
/// row (e.g. a different `CLAUDE_CONFIG_DIR`), and never creates files.
pub fn repair_memory_only(
    env: &PathEnv,
    hosts: &[MemoryHost],
    dry_run: bool,
) -> Result<MemoryInfectReport> {
    repair_memory_only_with_hooks(env, hosts, dry_run, &OperationHooks::default())
}

pub fn repair_memory_only_with_hooks(
    env: &PathEnv,
    hosts: &[MemoryHost],
    dry_run: bool,
    hooks: &OperationHooks<'_>,
) -> Result<MemoryInfectReport> {
    let _ = load_state_readonly(&env.home, env.xdg_state_home())?;

    let mut results = Vec::with_capacity(hosts.len());
    for &host in hosts {
        results.push(infect_one_host(
            env,
            host,
            dry_run,
            true,
            RevocationPolicy::PreserveRevocation,
            hooks,
        ));
    }
    Ok(MemoryInfectReport {
        results,
        dry_run,
        repair_only: true,
    })
}

fn find_slot_ledger_entry(
    state: &MemoryInfectState,
    host: MemoryHost,
    real_path_str: &str,
) -> Option<LedgerEntry> {
    match host {
        MemoryHost::OpenCode => state.find_opencode_slot_entry(real_path_str).cloned(),
        _ => state
            .find_entry(host.as_str(), real_path_str, host.block_id())
            .cloned(),
    }
}

fn infect_one_host(
    env: &PathEnv,
    host: MemoryHost,
    dry_run: bool,
    repair_only: bool,
    policy: RevocationPolicy,
    hooks: &OperationHooks<'_>,
) -> MemoryInfectHostResult {
    let slot_path = host.resolve_slot_path(env);

    // Decision D15 (Triage #6): Codex memory is out of v1 — never write.
    if !host.is_supported_v1() {
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome: MemoryInfectOutcome::Unsupported(CODEX_UNSUPPORTED_REASON.to_string()),
        };
    }

    if !repair_only && !host.is_present(env) {
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome: MemoryInfectOutcome::Absent,
        };
    }

    let approved_scope = match host.approved_scope(env) {
        Ok(s) => s,
        Err(e) => {
            return MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            }
        }
    };

    let initial_target = match resolve_safe_target(&slot_path, &approved_scope) {
        Ok(t) => t,
        Err(e) => {
            return MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            }
        }
    };

    // Repair-only NEVER creates files (Triage #2).
    if repair_only && matches!(initial_target, SafeTarget::Missing { .. }) {
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome: MemoryInfectOutcome::Refused(format!(
                "target {} does not exist; repair never creates files",
                initial_target.real_path().display()
            )),
        };
    }

    if dry_run {
        return match dry_run_infect_host(env, host, &initial_target, repair_only) {
            Ok(outcome) => MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome,
            },
            Err(e) => MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            },
        };
    }

    // Acquire shared HOME-scoped per-resolved-file lock before reading/mutating.
    let locked_real_path = initial_target.real_path().to_path_buf();
    let _file_lock = match ConfigFileLock::acquire_for_path(
        &env.home,
        env.xdg_state_home(),
        &locked_real_path,
    ) {
        Ok(l) => l,
        Err(e) => {
            return MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            }
        }
    };

    if let Some(hook) = hooks.after_lock_before_reresolve {
        hook(&locked_real_path);
    }

    // Re-resolve inside the lock and require exact locked path identity!
    let target = match resolve_safe_target(&slot_path, &approved_scope) {
        Ok(t) => t,
        Err(e) => {
            return MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            }
        }
    };
    if target.real_path() != locked_real_path {
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome: MemoryInfectOutcome::Refused(format!(
                "target path identity shifted under lock (locked {}, resolved {})",
                locked_real_path.display(),
                target.real_path().display()
            )),
        };
    }
    if repair_only && matches!(target, SafeTarget::Missing { .. }) {
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome: MemoryInfectOutcome::Refused(format!(
                "target {} disappeared under lock; repair never creates files",
                locked_real_path.display()
            )),
        };
    }
    let real_path = locked_real_path;
    let real_path_str = real_path.to_string_lossy().to_string();

    // Crash recovery for any interrupted previous op on this file (never clears revocation).
    if let Err(err) = reconcile_pending_op(env, host, &real_path_str) {
        let outcome = match err {
            ReconcileError::Conflict(m) => MemoryInfectOutcome::Conflict(m),
            ReconcileError::Refused(m) => MemoryInfectOutcome::Refused(m),
        };
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome,
        };
    }

    let state = match load_state_readonly(&env.home, env.xdg_state_home()) {
        Ok(s) => s,
        Err(e) => {
            return MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            }
        }
    };

    // Triage #5 (Codex P1-5): refuse shared destinations under the file lock.
    if let Err(e) = check_not_shared_with_other_host(env, host, &real_path, &state) {
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome: MemoryInfectOutcome::Refused(e.to_string()),
        };
    }

    let effective_policy = if repair_only {
        RevocationPolicy::PreserveRevocation
    } else {
        policy
    };
    if effective_policy == RevocationPolicy::PreserveRevocation && state.is_revoked(host.as_str()) {
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome: MemoryInfectOutcome::Refused(format!(
                "host {} memory is revoked; refusing non-explicit write",
                host.as_str()
            )),
        };
    }

    let existing_ledger = find_slot_ledger_entry(&state, host, &real_path_str);

    // Triage #2 (Codex P1-2): repair-only requires an exact unrevoked Owned ledger
    // row for `(host, resolved_real_path, entry)` checked under the file lock.
    if repair_only {
        match existing_ledger.as_ref() {
            None => {
                return MemoryInfectHostResult {
                    host,
                    path: slot_path,
                    outcome: MemoryInfectOutcome::Refused(format!(
                        "no ownership ledger entry for ({}, {}, {}); repair never installs without prior consent",
                        host.as_str(),
                        real_path.display(),
                        host.block_id()
                    )),
                };
            }
            Some(le) if le.state == LedgerEntryState::Conflict => {
                return MemoryInfectHostResult {
                    host,
                    path: slot_path,
                    outcome: MemoryInfectOutcome::Conflict(format!(
                        "ledger marks {} in conflict; repair refuses to overwrite",
                        real_path.display()
                    )),
                };
            }
            Some(_) => {}
        }
    }

    let (orig_text, file_mode, created_file, expected_existing) = match &target {
        SafeTarget::Existing { real_path, .. } => {
            match read_utf8_regular_with_identity(real_path) {
                Ok((text, mode, id)) => {
                    let sha = sha256_hex(text.as_bytes());
                    (Some(text), mode, false, Some((sha, id)))
                }
                Err(e) => {
                    return MemoryInfectHostResult {
                        host,
                        path: slot_path,
                        outcome: MemoryInfectOutcome::Refused(e.to_string()),
                    }
                }
            }
        }
        SafeTarget::Missing { .. } => (None, host.default_new_file_mode(), true, None),
    };

    let expectation = PreCommitExpectation {
        slot_path: slot_path.clone(),
        approved_scope,
        locked_real_path: real_path.clone(),
        expected_existing,
    };

    let outcome = match host.format() {
        SlotFormat::Markdown => apply_markdown_infect(
            env,
            host,
            &real_path,
            &real_path_str,
            orig_text.as_deref(),
            file_mode,
            created_file,
            existing_ledger.as_ref(),
            &expectation,
            repair_only,
            effective_policy,
            hooks,
        ),
        SlotFormat::OpencodeJson => apply_opencode_infect(
            env,
            host,
            &real_path,
            &real_path_str,
            orig_text.as_deref(),
            file_mode,
            created_file,
            existing_ledger.as_ref(),
            &expectation,
            repair_only,
            effective_policy,
            hooks,
        ),
        SlotFormat::KimiYaml => MemoryInfectOutcome::Refused("unsupported format".into()),
    };

    MemoryInfectHostResult {
        host,
        path: slot_path,
        outcome,
    }
}

fn dry_run_infect_host(
    env: &PathEnv,
    host: MemoryHost,
    target: &SafeTarget,
    repair_only: bool,
) -> Result<MemoryInfectOutcome> {
    let state = load_state_readonly(&env.home, env.xdg_state_home())?;
    check_not_shared_with_other_host(env, host, target.real_path(), &state)?;
    let real_path_str = target.real_path().to_string_lossy().to_string();

    if repair_only && state.is_revoked(host.as_str()) {
        return Ok(MemoryInfectOutcome::Refused(format!(
            "host {} memory is revoked; repair never clears revocation",
            host.as_str()
        )));
    }

    let orig_text = match target {
        SafeTarget::Existing { real_path, .. } => Some(read_utf8_regular(real_path)?),
        SafeTarget::Missing { .. } => {
            if repair_only {
                return Ok(MemoryInfectOutcome::Refused(format!(
                    "target {} does not exist; repair never creates files",
                    target.real_path().display()
                )));
            }
            None
        }
    };
    let cur_sha = orig_text.as_deref().map(|s| sha256_hex(s.as_bytes()));

    // Account for an interrupted pendingOp read-only so dry-run matches real run.
    let mut existing_ledger = find_slot_ledger_entry(&state, host, &real_path_str);
    if let Some(op) = state.pending_op_for(host.as_str(), &real_path_str) {
        if let Some(ref tmp) = op.tmp_path {
            validate_pending_tmp_path(Path::new(tmp), target.real_path())?;
        }
        if cur_sha == op.target_post_write_file_sha256 {
            match op.action {
                PendingAction::Undo => existing_ledger = None,
                PendingAction::Install | PendingAction::Update => {
                    if let Some(pe) = op.pending_entry.clone() {
                        existing_ledger = Some(pe);
                    }
                }
            }
        } else if cur_sha != op.pre_write_file_sha256 {
            return Ok(MemoryInfectOutcome::Conflict(
                "interrupted write diverged on disk".into(),
            ));
        }
    }

    if repair_only && existing_ledger.is_none() {
        return Ok(MemoryInfectOutcome::Refused(format!(
            "no ownership ledger entry for ({}, {}, {}); repair never installs without prior consent",
            host.as_str(),
            target.real_path().display(),
            host.block_id()
        )));
    }

    match host.format() {
        SlotFormat::Markdown => {
            let desired =
                render_memory_markdown_entry(&render_memory_only_pointer_body_for_env(env));
            if let Some(raw) = orig_text.as_deref() {
                let insp = inspect_markdown(raw)?;
                if insp.legacy_span.is_some() && existing_ledger.is_none() {
                    return Ok(MemoryInfectOutcome::Conflict(
                        "unmanaged legacy infect block present".into(),
                    ));
                }
                if let Some((s, e)) = insp.memory_span {
                    let found = &raw[s..e];
                    match existing_ledger.as_ref() {
                        Some(le) if le.state == LedgerEntryState::Conflict => {
                            return Ok(MemoryInfectOutcome::Conflict(
                                "ledger marks host slot in conflict".into(),
                            ))
                        }
                        Some(le) if sha256_hex(found.as_bytes()) == le.entry_sha256 => {
                            if let Some(reason) = detect_markdown_relocation(raw, (s, e), le) {
                                return Ok(MemoryInfectOutcome::Conflict(reason));
                            }
                            if found == desired {
                                return Ok(MemoryInfectOutcome::Unchanged);
                            }
                            return Ok(MemoryInfectOutcome::DryRun);
                        }
                        Some(_) => {
                            return Ok(MemoryInfectOutcome::Conflict(
                                "owned memory block was modified by user".into(),
                            ))
                        }
                        None => {
                            return Ok(MemoryInfectOutcome::Conflict(
                                "unmanaged memory block already present".into(),
                            ))
                        }
                    }
                }
            }
            if repair_only {
                if let Some(le) = existing_ledger.as_ref() {
                    if le.state == LedgerEntryState::Conflict {
                        return Ok(MemoryInfectOutcome::Conflict(
                            "ledger marks host slot in conflict".into(),
                        ));
                    }
                }
            }
            Ok(MemoryInfectOutcome::DryRun)
        }
        SlotFormat::OpencodeJson => {
            let desired_instr = resolved_memory_instructions_path(env);
            let desired_val = desired_instr.to_string_lossy().to_string();
            let desired_json = serde_json::to_string(&desired_val)?;
            let owned_str = existing_ledger
                .as_ref()
                .and_then(|le| decode_opencode_entry_string(&le.entry_bytes));
            let mut targets: Vec<&str> = vec![desired_val.as_str()];
            if let Some(ref os) = owned_str {
                if os != &desired_val {
                    targets.push(os.as_str());
                }
            }
            if let Some(raw) = orig_text.as_deref() {
                let insp = inspect_opencode_json_with_targets(raw, &targets)?;
                if insp.legacy_elem_idx.is_some() && existing_ledger.is_none() {
                    return Ok(MemoryInfectOutcome::Conflict(
                        "unmanaged legacy OpenCode infect entry present".into(),
                    ));
                }
                if let Some(le) = existing_ledger.as_ref() {
                    if repair_only && le.state == LedgerEntryState::Conflict {
                        return Ok(MemoryInfectOutcome::Conflict(
                            "ledger marks host slot in conflict".into(),
                        ));
                    }
                    if let Some(reason) = detect_opencode_in_place_tamper(raw, &insp, le) {
                        return Ok(MemoryInfectOutcome::Conflict(reason));
                    }
                }
                if let (Some(arr), Some(idx)) = (&insp.instructions_array, insp.memory_elem_idx) {
                    let elem = &arr.elements[idx];
                    let found = &raw[elem.start..elem.end];
                    match existing_ledger.as_ref() {
                        Some(le) if le.state == LedgerEntryState::Conflict => {
                            return Ok(MemoryInfectOutcome::Conflict(
                                "ledger marks host slot in conflict".into(),
                            ))
                        }
                        Some(le) if sha256_hex(found.as_bytes()) == le.entry_sha256 => {
                            if let Some(reason) = detect_opencode_relocation(raw, &insp, le) {
                                return Ok(MemoryInfectOutcome::Conflict(reason));
                            }
                            if found == desired_json {
                                // Also check whether the generated instruction file needs updating.
                                let desired_body =
                                    format!("{}\n", render_memory_only_pointer_body_for_env(env));
                                if let Ok(existing_body) = read_utf8_regular(&desired_instr) {
                                    if existing_body == desired_body {
                                        return Ok(MemoryInfectOutcome::Unchanged);
                                    }
                                }
                            }
                            return Ok(MemoryInfectOutcome::DryRun);
                        }
                        Some(_) => {
                            return Ok(MemoryInfectOutcome::Conflict(
                                "owned OpenCode memory entry was modified by user".into(),
                            ))
                        }
                        None => {
                            return Ok(MemoryInfectOutcome::Conflict(
                                "unmanaged OpenCode memory entry already present".into(),
                            ))
                        }
                    }
                }
            }
            Ok(MemoryInfectOutcome::DryRun)
        }
        SlotFormat::KimiYaml => Ok(MemoryInfectOutcome::Refused("unsupported format".into())),
    }
}

fn apply_anchors_to_entry(entry: &mut LedgerEntry, anchors: AnchorSnapshot) {
    entry.anchor_before_empty = anchors.anchor_before_empty;
    entry.entry_start_offset = anchors.entry_start_offset;
    entry.prefix_sha256 = anchors.prefix_sha256;
    entry.suffix_sha256 = anchors.suffix_sha256;
    entry.prefix_line_digests = anchors.prefix_line_digests;
    entry.opencode_elem_index = anchors.opencode_elem_index;
    entry.prefix_key_digests = anchors.prefix_key_digests;
}

#[allow(clippy::too_many_arguments)]
fn apply_markdown_infect(
    env: &PathEnv,
    host: MemoryHost,
    real_path: &Path,
    real_path_str: &str,
    orig_text: Option<&str>,
    file_mode: u32,
    created_file: bool,
    existing_ledger: Option<&LedgerEntry>,
    expectation: &PreCommitExpectation,
    repair_only: bool,
    policy: RevocationPolicy,
    hooks: &OperationHooks<'_>,
) -> MemoryInfectOutcome {
    let desired_entry = render_memory_markdown_entry(&render_memory_only_pointer_body_for_env(env));
    let desired_sha = sha256_hex(desired_entry.as_bytes());

    if let Some(raw) = orig_text {
        let insp = match inspect_markdown(raw) {
            Ok(i) => i,
            Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
        };

        if insp.legacy_span.is_some() && existing_ledger.is_none() {
            return MemoryInfectOutcome::Conflict(format!(
                "unmanaged legacy block present in {}; refusing overwrite",
                real_path.display()
            ));
        }

        if let Some((s, e)) = insp.memory_span {
            let found = &raw[s..e];
            match existing_ledger {
                Some(le) if le.state == LedgerEntryState::Conflict => {
                    return MemoryInfectOutcome::Conflict(format!(
                        "ledger marks {} in conflict; resolve manually before re-infecting",
                        real_path.display()
                    ));
                }
                Some(le) if sha256_hex(found.as_bytes()) == le.entry_sha256 => {
                    if let Some(reason) = detect_markdown_relocation(raw, (s, e), le) {
                        if let Err(err) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                            st.mark_entry_conflict(host.as_str(), real_path_str, host.block_id());
                            Ok(())
                        }) {
                            return MemoryInfectOutcome::Refused(err.to_string());
                        }
                        return MemoryInfectOutcome::Conflict(reason);
                    }
                    if found == desired_entry {
                        if policy == RevocationPolicy::ExplicitUserOptIn {
                            if let Err(err) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                                st.clear_revoked(host.as_str());
                                Ok(())
                            }) {
                                return MemoryInfectOutcome::Refused(err.to_string());
                            }
                        }
                        return MemoryInfectOutcome::Unchanged;
                    }
                    // Surgical in-place update of our unchanged owned block.
                    // Triage #1: never re-baseline `created_file` onto user content.
                    let user_edited = sha256_hex(raw.as_bytes()) != le.post_write_file_sha256;
                    let (post_text, anchors) = plan_markdown_replace(raw, (s, e), &desired_entry);
                    let mut updated_entry = le.clone();
                    if user_edited {
                        updated_entry.created_file = false;
                        updated_entry.pre_write_file_sha256 = None;
                    }
                    updated_entry.post_write_file_sha256 = sha256_hex(post_text.as_bytes());
                    updated_entry.entry_bytes = desired_entry;
                    updated_entry.entry_sha256 = desired_sha;
                    apply_anchors_to_entry(&mut updated_entry, anchors);
                    updated_entry.written_at = Utc::now().to_rfc3339();
                    return commit_file_write(
                        env,
                        host,
                        real_path,
                        real_path_str,
                        Some(sha256_hex(raw.as_bytes())),
                        &post_text,
                        file_mode,
                        PendingAction::Update,
                        updated_entry,
                        expectation,
                        policy,
                        hooks,
                    );
                }
                Some(_) => {
                    if let Err(err) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                        st.mark_entry_conflict(host.as_str(), real_path_str, host.block_id());
                        Ok(())
                    }) {
                        return MemoryInfectOutcome::Refused(err.to_string());
                    }
                    return MemoryInfectOutcome::Conflict(format!(
                        "owned block {} in {} was modified by user",
                        host.block_id(),
                        real_path.display()
                    ));
                }
                None => {
                    return MemoryInfectOutcome::Conflict(format!(
                        "unmanaged collision: {} already exists in {} without ownership ledger entry",
                        host.block_id(),
                        real_path.display()
                    ));
                }
            }
        }
    }

    // Fresh insertion (or repair re-inserting a stripped block into an existing file).
    let base = orig_text.unwrap_or("");
    let pre_sha = orig_text.map(|s| sha256_hex(s.as_bytes()));
    let plan = plan_markdown_insert(base, &desired_entry);
    let post_sha = sha256_hex(plan.post_text.as_bytes());
    let new_entry = LedgerEntry {
        host: host.as_str().to_string(),
        resolved_real_path: real_path_str.to_string(),
        block_id: host.block_id().to_string(),
        created_file: created_file && !repair_only,
        pre_write_file_sha256: pre_sha.clone(),
        post_write_file_sha256: post_sha,
        entry_bytes: plan.entry_bytes,
        entry_sha256: plan.entry_sha256,
        separator_before_bytes: plan.separator_before_bytes,
        separator_after_bytes: plan.separator_after_bytes,
        edit_kind: EditKind::MarkdownBlock,
        created_instructions_key: false,
        anchor_before_empty: plan.anchors.anchor_before_empty,
        entry_start_offset: plan.anchors.entry_start_offset,
        prefix_sha256: plan.anchors.prefix_sha256,
        suffix_sha256: plan.anchors.suffix_sha256,
        prefix_line_digests: plan.anchors.prefix_line_digests,
        opencode_elem_index: plan.anchors.opencode_elem_index,
        prefix_key_digests: plan.anchors.prefix_key_digests,
        writer_version: WRITER_VERSION.to_string(),
        written_at: Utc::now().to_rfc3339(),
        state: LedgerEntryState::Owned,
    };

    commit_file_write(
        env,
        host,
        real_path,
        real_path_str,
        pre_sha,
        &plan.post_text,
        file_mode,
        if repair_only {
            PendingAction::Update
        } else {
            PendingAction::Install
        },
        new_entry,
        expectation,
        policy,
        hooks,
    )
}

enum InstructionFileError {
    Conflict(String),
    Refused(String),
}

/// Atomically create or update the persona-free generated OpenCode instruction
/// file `$MAKAKOO_HOME/bootstrap/memory-instructions.md` under its own per-file
/// lock and record ownership in the ledger (Triage #6, Codex P1-6a).
///
/// Returns `(canonical_path, created_new, changed)`.
fn ensure_opencode_instruction_file(
    env: &PathEnv,
    repair_only: bool,
    hooks: &OperationHooks<'_>,
) -> std::result::Result<(PathBuf, bool, bool), InstructionFileError> {
    let scope = MemoryHost::scope_for_memory_instructions_file(env, &env.makakoo_home)
        .map_err(|e| InstructionFileError::Refused(e.to_string()))?;
    let nominal_path = memory_instructions_path(&env.makakoo_home);
    if let Ok(meta) = fs::symlink_metadata(&nominal_path) {
        if meta.file_type().is_symlink() {
            return Err(InstructionFileError::Refused(format!(
                "refusing symlinked instruction file {}",
                nominal_path.display()
            )));
        }
    }
    let initial_target = resolve_safe_target(&nominal_path, &scope)
        .map_err(|e| InstructionFileError::Refused(e.to_string()))?;
    if repair_only && matches!(initial_target, SafeTarget::Missing { .. }) {
        return Err(InstructionFileError::Refused(format!(
            "instruction file {} does not exist; repair never creates files",
            initial_target.real_path().display()
        )));
    }

    let locked_real_path = initial_target.real_path().to_path_buf();
    let _file_lock =
        ConfigFileLock::acquire_for_path(&env.home, env.xdg_state_home(), &locked_real_path)
            .map_err(|e| InstructionFileError::Refused(e.to_string()))?;

    let target = resolve_safe_target(&nominal_path, &scope)
        .map_err(|e| InstructionFileError::Refused(e.to_string()))?;
    if target.real_path() != locked_real_path {
        return Err(InstructionFileError::Refused(format!(
            "instruction file identity shifted under lock (locked {}, resolved {})",
            locked_real_path.display(),
            target.real_path().display()
        )));
    }
    let real_path_str = locked_real_path.to_string_lossy().to_string();

    if let Err(err) = reconcile_pending_op(env, MemoryHost::OpenCode, &real_path_str) {
        return Err(match err {
            ReconcileError::Conflict(m) => InstructionFileError::Conflict(m),
            ReconcileError::Refused(m) => InstructionFileError::Refused(m),
        });
    }

    let state = load_state_readonly(&env.home, env.xdg_state_home())
        .map_err(|e| InstructionFileError::Refused(e.to_string()))?;
    let existing_ledger = state
        .find_entry(
            MemoryHost::OpenCode.as_str(),
            &real_path_str,
            MEMORY_INSTRUCTIONS_FILE_BLOCK_ID,
        )
        .cloned();

    let desired_body = format!("{}\n", render_memory_only_pointer_body_for_env(env));
    let desired_sha = sha256_hex(desired_body.as_bytes());

    let (pre_sha, file_mode, created_file, expected_existing, action) = match &target {
        SafeTarget::Existing { real_path, .. } => {
            let (raw, mode, id) = read_utf8_regular_with_identity(real_path)
                .map_err(|e| InstructionFileError::Refused(e.to_string()))?;
            let cur_sha = sha256_hex(raw.as_bytes());
            match existing_ledger.as_ref() {
                Some(le) if le.state == LedgerEntryState::Conflict => {
                    return Err(InstructionFileError::Conflict(format!(
                        "ledger marks {} in conflict; resolve manually before re-infecting",
                        real_path.display()
                    )));
                }
                Some(le) if cur_sha == le.entry_sha256 => {
                    if raw == desired_body {
                        return Ok((locked_real_path, false, false));
                    }
                    (
                        Some(cur_sha.clone()),
                        mode,
                        le.created_file,
                        Some((cur_sha, id)),
                        PendingAction::Update,
                    )
                }
                Some(_) => {
                    let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
                        st.mark_entry_conflict(
                            MemoryHost::OpenCode.as_str(),
                            &real_path_str,
                            MEMORY_INSTRUCTIONS_FILE_BLOCK_ID,
                        );
                        Ok(())
                    });
                    return Err(InstructionFileError::Conflict(format!(
                        "owned instruction file {} was modified by user",
                        real_path.display()
                    )));
                }
                None => {
                    return Err(InstructionFileError::Conflict(format!(
                        "unmanaged instruction file {} already exists without ownership ledger entry",
                        real_path.display()
                    )));
                }
            }
        }
        SafeTarget::Missing { .. } => {
            if repair_only {
                return Err(InstructionFileError::Refused(format!(
                    "instruction file {} does not exist; repair never creates files",
                    locked_real_path.display()
                )));
            }
            (None, 0o644, true, None, PendingAction::Install)
        }
    };

    let entry = LedgerEntry {
        host: MemoryHost::OpenCode.as_str().to_string(),
        resolved_real_path: real_path_str.clone(),
        block_id: MEMORY_INSTRUCTIONS_FILE_BLOCK_ID.to_string(),
        created_file,
        pre_write_file_sha256: pre_sha.clone(),
        post_write_file_sha256: desired_sha.clone(),
        entry_bytes: desired_body.clone(),
        entry_sha256: desired_sha.clone(),
        separator_before_bytes: String::new(),
        separator_after_bytes: String::new(),
        edit_kind: EditKind::MarkdownBlock,
        created_instructions_key: false,
        anchor_before_empty: true,
        entry_start_offset: 0,
        prefix_sha256: sha256_hex(b""),
        suffix_sha256: sha256_hex(b""),
        prefix_line_digests: Vec::new(),
        opencode_elem_index: None,
        prefix_key_digests: Vec::new(),
        writer_version: WRITER_VERSION.to_string(),
        written_at: Utc::now().to_rfc3339(),
        state: LedgerEntryState::Owned,
    };

    let tmp_path = next_sibling_tmp_path(&locked_real_path)
        .map_err(|e| InstructionFileError::Refused(e.to_string()))?;
    let op_id = next_op_id();
    let pending = PendingOp {
        op_id: op_id.clone(),
        host: MemoryHost::OpenCode.as_str().to_string(),
        resolved_real_path: real_path_str.clone(),
        block_id: MEMORY_INSTRUCTIONS_FILE_BLOCK_ID.to_string(),
        action,
        pre_write_file_sha256: pre_sha,
        target_post_write_file_sha256: Some(desired_sha),
        entry_sha256: entry.entry_sha256.clone(),
        tmp_path: Some(tmp_path.to_string_lossy().to_string()),
        started_at: Utc::now().to_rfc3339(),
        pending_entry: Some(entry.clone()),
    };
    mutate_state(&env.home, env.xdg_state_home(), |st| {
        st.set_pending_op(pending);
        Ok(())
    })
    .map_err(|e| InstructionFileError::Refused(e.to_string()))?;

    if let Err(e) = stage_atomic_temp_file(&tmp_path, desired_body.as_bytes(), file_mode) {
        let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.clear_pending_op(&op_id);
            Ok(())
        });
        return Err(InstructionFileError::Refused(e.to_string()));
    }

    let expectation = PreCommitExpectation {
        slot_path: nominal_path,
        approved_scope: scope,
        locked_real_path: locked_real_path.clone(),
        expected_existing,
    };
    if let Err(e) = commit_atomic_rename_verified(&tmp_path, &expectation, hooks.before_commit) {
        let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.clear_pending_op(&op_id);
            Ok(())
        });
        return Err(InstructionFileError::Refused(e.to_string()));
    }

    mutate_state(&env.home, env.xdg_state_home(), |st| {
        st.clear_pending_op(&op_id);
        st.upsert_entry(entry);
        Ok(())
    })
    .map_err(|e| InstructionFileError::Refused(e.to_string()))?;

    Ok((
        locked_real_path,
        created_file && action == PendingAction::Install,
        true,
    ))
}

/// Remove a generated OpenCode instruction file (`memory-instructions.md`) ONLY
/// when NO host ledger entry references it AND the file on disk is still
/// untouched and owned (Triage #6).
fn cleanup_unreferenced_instruction_file(
    env: &PathEnv,
    instr_real_path_str: &str,
    hooks: &OperationHooks<'_>,
) -> Option<MemoryUninfectHostResult> {
    let instr_path = PathBuf::from(instr_real_path_str);
    let state = match load_state_readonly(&env.home, env.xdg_state_home()) {
        Ok(s) => s,
        Err(e) => {
            return Some(MemoryUninfectHostResult {
                host: MemoryHost::OpenCode,
                path: instr_path,
                revoked: true,
                residual_wiring: Vec::new(),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            })
        }
    };
    if state.any_host_references_instruction_file(instr_real_path_str) {
        return None;
    }
    state.find_entry(
        MemoryHost::OpenCode.as_str(),
        instr_real_path_str,
        MEMORY_INSTRUCTIONS_FILE_BLOCK_ID,
    )?;

    let scope = match MemoryHost::OpenCode.scope_for_recorded_destination(env, &instr_path) {
        Ok(s) => s,
        Err(e) => {
            return Some(MemoryUninfectHostResult {
                host: MemoryHost::OpenCode,
                path: instr_path,
                revoked: true,
                residual_wiring: Vec::new(),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            })
        }
    };

    let _lock = match ConfigFileLock::acquire_for_path(&env.home, env.xdg_state_home(), &instr_path)
    {
        Ok(l) => l,
        Err(e) => {
            return Some(MemoryUninfectHostResult {
                host: MemoryHost::OpenCode,
                path: instr_path,
                revoked: true,
                residual_wiring: Vec::new(),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            })
        }
    };

    if let Err(err) = reconcile_pending_op(env, MemoryHost::OpenCode, instr_real_path_str) {
        let outcome = match err {
            ReconcileError::Conflict(m) => MemoryUninfectOutcome::Conflict(m),
            ReconcileError::Refused(m) => MemoryUninfectOutcome::Refused(m),
        };
        return Some(MemoryUninfectHostResult {
            host: MemoryHost::OpenCode,
            path: instr_path,
            revoked: true,
            residual_wiring: Vec::new(),
            outcome,
        });
    }

    // Re-check reference count under the file lock.
    let fresh_state = match load_state_readonly(&env.home, env.xdg_state_home()) {
        Ok(s) => s,
        Err(e) => {
            return Some(MemoryUninfectHostResult {
                host: MemoryHost::OpenCode,
                path: instr_path,
                revoked: true,
                residual_wiring: Vec::new(),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            })
        }
    };
    if fresh_state.any_host_references_instruction_file(instr_real_path_str) {
        return None;
    }
    let entry = fresh_state
        .find_entry(
            MemoryHost::OpenCode.as_str(),
            instr_real_path_str,
            MEMORY_INSTRUCTIONS_FILE_BLOCK_ID,
        )
        .cloned()?;

    match fs::symlink_metadata(&instr_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
                st.remove_entry(
                    MemoryHost::OpenCode.as_str(),
                    instr_real_path_str,
                    MEMORY_INSTRUCTIONS_FILE_BLOCK_ID,
                );
                Ok(())
            });
            return None;
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            return Some(MemoryUninfectHostResult {
                host: MemoryHost::OpenCode,
                path: instr_path,
                revoked: true,
                residual_wiring: Vec::new(),
                outcome: MemoryUninfectOutcome::Refused(format!(
                    "refusing to unlink non-regular or symlinked instruction file {}",
                    instr_real_path_str
                )),
            });
        }
        Err(e) => {
            return Some(MemoryUninfectHostResult {
                host: MemoryHost::OpenCode,
                path: instr_path,
                revoked: true,
                residual_wiring: Vec::new(),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            });
        }
        Ok(_) => {}
    }

    let (raw, _, file_id) = match read_utf8_regular_with_identity(&instr_path) {
        Ok(v) => v,
        Err(e) => {
            return Some(MemoryUninfectHostResult {
                host: MemoryHost::OpenCode,
                path: instr_path,
                revoked: true,
                residual_wiring: Vec::new(),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            })
        }
    };
    let cur_sha = sha256_hex(raw.as_bytes());
    if cur_sha != entry.post_write_file_sha256 || !entry.created_file {
        let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.mark_entry_conflict(
                MemoryHost::OpenCode.as_str(),
                instr_real_path_str,
                MEMORY_INSTRUCTIONS_FILE_BLOCK_ID,
            );
            Ok(())
        });
        return Some(MemoryUninfectHostResult {
            host: MemoryHost::OpenCode,
            path: instr_path,
            revoked: true,
            residual_wiring: Vec::new(),
            outcome: MemoryUninfectOutcome::Conflict(format!(
                "owned instruction file {} was modified by user; refusing unlink",
                instr_real_path_str
            )),
        });
    }

    let expectation = PreCommitExpectation {
        slot_path: instr_path.clone(),
        approved_scope: scope,
        locked_real_path: instr_path.clone(),
        expected_existing: Some((cur_sha.clone(), file_id)),
    };
    let op_id = next_op_id();
    let pending = PendingOp {
        op_id: op_id.clone(),
        host: MemoryHost::OpenCode.as_str().to_string(),
        resolved_real_path: instr_real_path_str.to_string(),
        block_id: MEMORY_INSTRUCTIONS_FILE_BLOCK_ID.to_string(),
        action: PendingAction::Undo,
        pre_write_file_sha256: Some(cur_sha),
        target_post_write_file_sha256: None,
        entry_sha256: entry.entry_sha256.clone(),
        tmp_path: None,
        started_at: Utc::now().to_rfc3339(),
        pending_entry: None,
    };
    if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
        st.set_pending_op(pending);
        Ok(())
    }) {
        return Some(MemoryUninfectHostResult {
            host: MemoryHost::OpenCode,
            path: instr_path,
            revoked: true,
            residual_wiring: Vec::new(),
            outcome: MemoryUninfectOutcome::Refused(e.to_string()),
        });
    }

    if let Err(e) = commit_unlink_verified(&expectation, hooks.before_commit) {
        let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.clear_pending_op(&op_id);
            Ok(())
        });
        return Some(MemoryUninfectHostResult {
            host: MemoryHost::OpenCode,
            path: instr_path,
            revoked: true,
            residual_wiring: Vec::new(),
            outcome: MemoryUninfectOutcome::Refused(e.to_string()),
        });
    }

    let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
        st.clear_pending_op(&op_id);
        st.remove_entry(
            MemoryHost::OpenCode.as_str(),
            instr_real_path_str,
            MEMORY_INSTRUCTIONS_FILE_BLOCK_ID,
        );
        Ok(())
    });
    None
}

#[allow(clippy::too_many_arguments)]
fn apply_opencode_infect(
    env: &PathEnv,
    host: MemoryHost,
    real_path: &Path,
    real_path_str: &str,
    orig_text: Option<&str>,
    file_mode: u32,
    created_file: bool,
    existing_ledger: Option<&LedgerEntry>,
    expectation: &PreCommitExpectation,
    repair_only: bool,
    policy: RevocationPolicy,
    hooks: &OperationHooks<'_>,
) -> MemoryInfectOutcome {
    let desired_instr_best = resolved_memory_instructions_path(env);
    let desired_val_preview = desired_instr_best.to_string_lossy().to_string();
    let owned_str = existing_ledger.and_then(|le| decode_opencode_entry_string(&le.entry_bytes));
    let mut inspect_targets: Vec<&str> = vec![desired_val_preview.as_str()];
    if let Some(ref os) = owned_str {
        if os != &desired_val_preview {
            inspect_targets.push(os.as_str());
        }
    }

    // Validate `opencode.json` BEFORE writing `$MAKAKOO_HOME/bootstrap/memory-instructions.md`
    // so malformed/conflicted JSON leaves zero side-effect files behind.
    let pre_insp = if let Some(raw) = orig_text {
        let insp = match inspect_opencode_json_with_targets(raw, &inspect_targets) {
            Ok(i) => i,
            Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
        };
        if insp.legacy_elem_idx.is_some() && existing_ledger.is_none() {
            return MemoryInfectOutcome::Conflict(format!(
                "unmanaged legacy OpenCode entry present in {}; refusing overwrite",
                real_path.display()
            ));
        }
        if let Some(le) = existing_ledger {
            if let Some(reason) = detect_opencode_in_place_tamper(raw, &insp, le) {
                if let Err(err) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                    st.mark_entry_conflict(host.as_str(), real_path_str, &le.block_id);
                    Ok(())
                }) {
                    return MemoryInfectOutcome::Refused(err.to_string());
                }
                return MemoryInfectOutcome::Conflict(reason);
            }
        }
        if let (Some(arr), Some(idx)) = (&insp.instructions_array, insp.memory_elem_idx) {
            let elem = &arr.elements[idx];
            let found = &raw[elem.start..elem.end];
            match existing_ledger {
                Some(le) if le.state == LedgerEntryState::Conflict => {
                    return MemoryInfectOutcome::Conflict(format!(
                        "ledger marks {} in conflict; resolve manually before re-infecting",
                        real_path.display()
                    ));
                }
                Some(le) if sha256_hex(found.as_bytes()) == le.entry_sha256 => {
                    if let Some(reason) = detect_opencode_relocation(raw, &insp, le) {
                        if let Err(err) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                            st.mark_entry_conflict(host.as_str(), real_path_str, &le.block_id);
                            Ok(())
                        }) {
                            return MemoryInfectOutcome::Refused(err.to_string());
                        }
                        return MemoryInfectOutcome::Conflict(reason);
                    }
                }
                Some(le) => {
                    if let Err(err) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                        st.mark_entry_conflict(host.as_str(), real_path_str, &le.block_id);
                        Ok(())
                    }) {
                        return MemoryInfectOutcome::Refused(err.to_string());
                    }
                    return MemoryInfectOutcome::Conflict(format!(
                        "owned OpenCode entry {} in {} was modified by user",
                        le.block_id,
                        real_path.display()
                    ));
                }
                None => {
                    return MemoryInfectOutcome::Conflict(format!(
                        "unmanaged collision: {} already exists in {} without ownership ledger entry",
                        host.block_id(),
                        real_path.display()
                    ));
                }
            }
        }
        Some(insp)
    } else {
        None
    };

    // Atomically write/verify `$MAKAKOO_HOME/bootstrap/memory-instructions.md`.
    let (instr_real_path, created_instr_now, instr_changed) =
        match ensure_opencode_instruction_file(env, repair_only, hooks) {
            Ok(res) => res,
            Err(InstructionFileError::Conflict(m)) => return MemoryInfectOutcome::Conflict(m),
            Err(InstructionFileError::Refused(m)) => return MemoryInfectOutcome::Refused(m),
        };
    let desired_val = instr_real_path.to_string_lossy().to_string();
    let desired_json = match serde_json::to_string(&desired_val) {
        Ok(s) => s,
        Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
    };

    if let (Some(raw), Some(insp)) = (orig_text, pre_insp.as_ref()) {
        if let (Some(arr), Some(idx)) = (&insp.instructions_array, insp.memory_elem_idx) {
            let elem = &arr.elements[idx];
            let found = &raw[elem.start..elem.end];
            if let Some(le) = existing_ledger {
                if found == desired_json && le.block_id == host.block_id() {
                    if policy == RevocationPolicy::ExplicitUserOptIn {
                        if let Err(err) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                            st.clear_revoked(host.as_str());
                            Ok(())
                        }) {
                            return MemoryInfectOutcome::Refused(err.to_string());
                        }
                    }
                    return if instr_changed {
                        MemoryInfectOutcome::Updated
                    } else {
                        MemoryInfectOutcome::Unchanged
                    };
                }

                // Surgical in-place replacement (handles MAKAKOO_HOME relocation
                // AND CW-4.1 tagged-prose -> path migration).
                let (post_text, new_entry_json, new_entry_sha, anchors) =
                    match plan_opencode_replace(raw, (elem.start, elem.end), &desired_val) {
                        Ok(res) => res,
                        Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
                    };

                // Triage #1 (Codex P1-1): a pointer update MUST NOT re-baseline
                // `created_file` onto user content (any edit, user key, or extra instruction).
                let user_edited = sha256_hex(raw.as_bytes()) != le.post_write_file_sha256;
                let has_only_owned = insp.root.members.len() == 1
                    && arr.elements.len() == 1
                    && le.created_instructions_key;
                let mut updated_entry = le.clone();
                updated_entry.block_id = host.block_id().to_string();
                if user_edited || !has_only_owned {
                    updated_entry.created_file = false;
                    updated_entry.pre_write_file_sha256 = None;
                }
                updated_entry.post_write_file_sha256 = sha256_hex(post_text.as_bytes());
                updated_entry.entry_bytes = new_entry_json;
                updated_entry.entry_sha256 = new_entry_sha;
                apply_anchors_to_entry(&mut updated_entry, anchors);
                updated_entry.written_at = Utc::now().to_rfc3339();

                let outcome = commit_file_write(
                    env,
                    host,
                    real_path,
                    real_path_str,
                    Some(sha256_hex(raw.as_bytes())),
                    &post_text,
                    file_mode,
                    PendingAction::Update,
                    updated_entry,
                    expectation,
                    policy,
                    hooks,
                );
                if matches!(outcome, MemoryInfectOutcome::Updated) {
                    // Clean up the old generated instruction file if MAKAKOO_HOME
                    // moved and no host references it anymore.
                    if let Some(ref old_path) = owned_str {
                        if old_path != &desired_val
                            && !old_path
                                .starts_with(crate::infect::slots::MEMORY_JSON_TAG_FINGERPRINT)
                        {
                            let _ = cleanup_unreferenced_instruction_file(env, old_path, hooks);
                        }
                    }
                } else if created_instr_now {
                    let _ = cleanup_unreferenced_instruction_file(env, &desired_val, hooks);
                }
                return outcome;
            }
        }
    }

    let pre_sha = orig_text.map(|s| sha256_hex(s.as_bytes()));
    let plan = match plan_opencode_insert(orig_text, &desired_val) {
        Ok(p) => p,
        Err(e) => {
            if created_instr_now {
                let _ = cleanup_unreferenced_instruction_file(env, &desired_val, hooks);
            }
            return MemoryInfectOutcome::Refused(e.to_string());
        }
    };
    let post_sha = sha256_hex(plan.post_text.as_bytes());
    let new_entry = LedgerEntry {
        host: host.as_str().to_string(),
        resolved_real_path: real_path_str.to_string(),
        block_id: host.block_id().to_string(),
        created_file: created_file && !repair_only,
        pre_write_file_sha256: pre_sha.clone(),
        post_write_file_sha256: post_sha,
        entry_bytes: plan.entry_bytes,
        entry_sha256: plan.entry_sha256,
        separator_before_bytes: plan.separator_before_bytes,
        separator_after_bytes: plan.separator_after_bytes,
        edit_kind: EditKind::OpencodeJson,
        created_instructions_key: plan.created_instructions_key,
        anchor_before_empty: plan.anchors.anchor_before_empty,
        entry_start_offset: plan.anchors.entry_start_offset,
        prefix_sha256: plan.anchors.prefix_sha256,
        suffix_sha256: plan.anchors.suffix_sha256,
        prefix_line_digests: plan.anchors.prefix_line_digests,
        opencode_elem_index: plan.anchors.opencode_elem_index,
        prefix_key_digests: plan.anchors.prefix_key_digests,
        writer_version: WRITER_VERSION.to_string(),
        written_at: Utc::now().to_rfc3339(),
        state: LedgerEntryState::Owned,
    };

    let outcome = commit_file_write(
        env,
        host,
        real_path,
        real_path_str,
        pre_sha,
        &plan.post_text,
        file_mode,
        if repair_only {
            PendingAction::Update
        } else {
            PendingAction::Install
        },
        new_entry,
        expectation,
        policy,
        hooks,
    );
    if matches!(
        outcome,
        MemoryInfectOutcome::Installed | MemoryInfectOutcome::Updated
    ) {
        if let Some(le) = existing_ledger {
            if le.block_id != host.block_id() {
                let old_block_id = le.block_id.clone();
                let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
                    st.remove_entry(host.as_str(), real_path_str, &old_block_id);
                    Ok(())
                });
            }
        }
    } else if created_instr_now {
        let _ = cleanup_unreferenced_instruction_file(env, &desired_val, hooks);
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
fn commit_file_write(
    env: &PathEnv,
    host: MemoryHost,
    real_path: &Path,
    real_path_str: &str,
    pre_sha: Option<String>,
    post_text: &str,
    file_mode: u32,
    action: PendingAction,
    ledger_entry: LedgerEntry,
    expectation: &PreCommitExpectation,
    policy: RevocationPolicy,
    hooks: &OperationHooks<'_>,
) -> MemoryInfectOutcome {
    let tmp_path = match next_sibling_tmp_path(real_path) {
        Ok(p) => p,
        Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
    };

    // Write-ahead (Triage #5): record pendingOp BEFORE staging the temp file so
    // a crash at any point cannot orphan an untracked copy in the host config dir.
    let op_id = next_op_id();
    let pending = PendingOp {
        op_id: op_id.clone(),
        host: host.as_str().to_string(),
        resolved_real_path: real_path_str.to_string(),
        block_id: host.block_id().to_string(),
        action,
        pre_write_file_sha256: pre_sha,
        target_post_write_file_sha256: Some(ledger_entry.post_write_file_sha256.clone()),
        entry_sha256: ledger_entry.entry_sha256.clone(),
        tmp_path: Some(tmp_path.to_string_lossy().to_string()),
        started_at: Utc::now().to_rfc3339(),
        pending_entry: Some(ledger_entry.clone()),
    };
    if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
        st.set_pending_op(pending);
        Ok(())
    }) {
        return MemoryInfectOutcome::Refused(e.to_string());
    }

    if hooks.abort_before_stage {
        return MemoryInfectOutcome::Refused("simulated crash before staging temp file".into());
    }

    if let Err(e) = stage_atomic_temp_file(&tmp_path, post_text.as_bytes(), file_mode) {
        let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.clear_pending_op(&op_id);
            Ok(())
        });
        return MemoryInfectOutcome::Refused(e.to_string());
    }

    // Re-verify real path, (dev, ino), and pre-write hash immediately before rename.
    if let Err(e) = commit_atomic_rename_verified(&tmp_path, expectation, hooks.before_commit) {
        let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.clear_pending_op(&op_id);
            Ok(())
        });
        return MemoryInfectOutcome::Refused(e.to_string());
    }

    if hooks.abort_after_rename {
        return MemoryInfectOutcome::Refused(
            "simulated crash after rename before ledger commit".into(),
        );
    }

    // Verify canonical path after rename still matches locked path & approved scope.
    let canon = match fs::canonicalize(real_path) {
        Ok(c) => c,
        Err(e) => {
            return MemoryInfectOutcome::Refused(format!("post-rename canonicalize failed: {e}"))
        }
    };
    if canon != expectation.locked_real_path {
        return MemoryInfectOutcome::Refused(format!(
            "post-rename canonical path {} differs from locked path {}",
            canon.display(),
            expectation.locked_real_path.display()
        ));
    }
    if let Err(e) = expectation.approved_scope.check(&canon) {
        return MemoryInfectOutcome::Refused(e.to_string());
    }

    if hooks.fail_post_commit_state {
        return MemoryInfectOutcome::Refused(
            "simulated post-commit ledger mutation failure".into(),
        );
    }

    if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
        st.clear_pending_op(&op_id);
        if policy == RevocationPolicy::ExplicitUserOptIn {
            st.clear_revoked(host.as_str());
        }
        // When migrating an OpenCode CW-4.1 tagged-prose ledger entry to the
        // new path-entry block ID, drop the legacy row atomically in the same write.
        if host == MemoryHost::OpenCode && ledger_entry.block_id == MEMORY_OPENCODE_BLOCK_ID {
            st.remove_entry(
                host.as_str(),
                real_path_str,
                MEMORY_OPENCODE_LEGACY_BLOCK_ID,
            );
        }
        st.upsert_entry(ledger_entry);
        Ok(())
    }) {
        return MemoryInfectOutcome::Refused(e.to_string());
    }

    match action {
        PendingAction::Install => MemoryInfectOutcome::Installed,
        PendingAction::Update => MemoryInfectOutcome::Updated,
        PendingAction::Undo => unreachable!("commit_file_write is only used for Install/Update"),
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 2. Confined memory-only uninfect (durable revocation + ownership-safe undo)
// ───────────────────────────────────────────────────────────────────────────

pub fn uninfect_memory_only(
    env: &PathEnv,
    hosts: &[MemoryHost],
    dry_run: bool,
) -> Result<MemoryUninfectReport> {
    uninfect_memory_only_with_hooks(env, hosts, dry_run, &OperationHooks::default())
}

pub fn uninfect_memory_only_with_hooks(
    env: &PathEnv,
    hosts: &[MemoryHost],
    dry_run: bool,
    hooks: &OperationHooks<'_>,
) -> Result<MemoryUninfectReport> {
    let initial_state = load_state_readonly(&env.home, env.xdg_state_home())?;

    let mut results = Vec::new();
    for &host in hosts {
        // Triage #4 (Codex P1-4): collect EVERY recorded slot destination for
        // `host` from both `entries` and `pending_ops`, so a host connected
        // under an env override (e.g. `CLAUDE_CONFIG_DIR=A`) is still cleaned
        // under its lock even when the override is now unset.
        let mut recorded_slot_paths: Vec<PathBuf> = Vec::new();
        for e in initial_state.entries_for_host(host.as_str()) {
            if e.block_id == MEMORY_INSTRUCTIONS_FILE_BLOCK_ID {
                continue;
            }
            let p = PathBuf::from(&e.resolved_real_path);
            if !recorded_slot_paths.contains(&p) {
                recorded_slot_paths.push(p);
            }
        }
        for op in initial_state.pending_ops_for_host(host.as_str()) {
            if op.block_id == MEMORY_INSTRUCTIONS_FILE_BLOCK_ID {
                continue;
            }
            let p = PathBuf::from(&op.resolved_real_path);
            if !recorded_slot_paths.contains(&p) {
                recorded_slot_paths.push(p);
            }
        }

        let current_slot = host.resolve_slot_path(env);
        let current_best = canonicalize_best_effort(&current_slot);

        if recorded_slot_paths.is_empty() {
            results.push(uninfect_one_destination(
                env,
                host,
                &current_slot,
                false,
                dry_run,
                hooks,
            ));
        } else {
            let mut current_covered = false;
            for rec_path in &recorded_slot_paths {
                if rec_path == &current_best || rec_path == &current_slot {
                    current_covered = true;
                }
                results.push(uninfect_one_destination(
                    env, host, rec_path, true, dry_run, hooks,
                ));
            }
            // If the current env resolves to a distinct path that exists on
            // disk, inspect it too so unmanaged blocks or refusals there are
            // surfaced, without emitting a spurious AlreadyAbsent.
            if !current_covered && fs::symlink_metadata(&current_slot).is_ok() {
                let extra =
                    uninfect_one_destination(env, host, &current_slot, false, dry_run, hooks);
                if extra.outcome != MemoryUninfectOutcome::AlreadyAbsent {
                    results.push(extra);
                }
            }
        }

        // Triage #6 (OpenCode): delete generated `$MAKAKOO_HOME/bootstrap/memory-instructions.md`
        // only when no host ledger entry still references it.
        if host == MemoryHost::OpenCode && !dry_run {
            if let Ok(fresh_state) = load_state_readonly(&env.home, env.xdg_state_home()) {
                let instr_files: Vec<String> = fresh_state
                    .entries_for_host(host.as_str())
                    .into_iter()
                    .filter(|e| e.block_id == MEMORY_INSTRUCTIONS_FILE_BLOCK_ID)
                    .map(|e| e.resolved_real_path.clone())
                    .collect();
                for instr_path in instr_files {
                    if let Some(err_res) =
                        cleanup_unreferenced_instruction_file(env, &instr_path, hooks)
                    {
                        results.push(err_res);
                    }
                }
            }
        }
    }
    Ok(MemoryUninfectReport { results, dry_run })
}

fn persist_revocation(env: &PathEnv, host: MemoryHost) -> Result<()> {
    mutate_state(&env.home, env.xdg_state_home(), |st| {
        st.set_revoked(host.as_str(), "uninfect-memory-only");
        Ok(())
    })
}

fn uninfect_one_destination(
    env: &PathEnv,
    host: MemoryHost,
    target_path: &Path,
    is_recorded_dest: bool,
    dry_run: bool,
    hooks: &OperationHooks<'_>,
) -> MemoryUninfectHostResult {
    let slot_path = target_path.to_path_buf();

    // For recorded destinations (e.g. a prior `CLAUDE_CONFIG_DIR=A`), reject
    // symlinks or non-regular files immediately with the exact recorded path.
    if is_recorded_dest {
        match fs::symlink_metadata(&slot_path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                let revoked = if !dry_run {
                    persist_revocation(env, host).is_ok()
                } else {
                    false
                };
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path.clone(),
                    revoked,
                    residual_wiring: detect_residual_wiring(env, host, None),
                    outcome: MemoryUninfectOutcome::Refused(format!(
                        "refusing non-regular or symlinked recorded destination {}",
                        slot_path.display()
                    )),
                };
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                let revoked = if !dry_run {
                    persist_revocation(env, host).is_ok()
                } else {
                    false
                };
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path.clone(),
                    revoked,
                    residual_wiring: detect_residual_wiring(env, host, None),
                    outcome: MemoryUninfectOutcome::Refused(format!(
                        "cannot inspect recorded destination {}: {e}",
                        slot_path.display()
                    )),
                };
            }
            _ => {}
        }
    }

    let approved_scope = if is_recorded_dest {
        host.scope_for_recorded_destination(env, &slot_path)
    } else {
        host.approved_scope(env)
    };
    let approved_scope = match approved_scope {
        Ok(s) => s,
        Err(e) => {
            let revoked = if !dry_run {
                persist_revocation(env, host).is_ok()
            } else {
                false
            };
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked,
                residual_wiring: detect_residual_wiring(env, host, None),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            };
        }
    };

    let initial_target = match resolve_safe_target(&slot_path, &approved_scope) {
        Ok(t) => t,
        Err(e) => {
            let revoked = if !dry_run {
                persist_revocation(env, host).is_ok()
            } else {
                false
            };
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked,
                residual_wiring: detect_residual_wiring(env, host, None),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            };
        }
    };

    if dry_run {
        return dry_run_uninfect_host(env, host, &slot_path, &initial_target);
    }

    // Acquire shared per-file lock FIRST so concurrent writers cannot race with
    // revocation + crash recovery + undo. If lock acquisition fails, still
    // persist the durable revocation before returning Refused.
    let locked_real_path = initial_target.real_path().to_path_buf();
    let _file_lock = match ConfigFileLock::acquire_for_path(
        &env.home,
        env.xdg_state_home(),
        &locked_real_path,
    ) {
        Ok(l) => l,
        Err(e) => {
            let revoked = persist_revocation(env, host).is_ok();
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked,
                residual_wiring: detect_residual_wiring(env, host, None),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            };
        }
    };

    // Persist durable revocation INSIDE the lock before recovery/undo.
    if let Err(e) = persist_revocation(env, host) {
        return MemoryUninfectHostResult {
            host,
            path: slot_path,
            revoked: false,
            residual_wiring: detect_residual_wiring(env, host, None),
            outcome: MemoryUninfectOutcome::Refused(e.to_string()),
        };
    }

    if let Some(hook) = hooks.after_lock_before_reresolve {
        hook(&locked_real_path);
    }

    // Re-validate inside the lock and require exact locked path identity!
    let target = match resolve_safe_target(&slot_path, &approved_scope) {
        Ok(t) => t,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                residual_wiring: detect_residual_wiring(env, host, None),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };
    if target.real_path() != locked_real_path {
        return MemoryUninfectHostResult {
            host,
            path: slot_path,
            revoked: true,
            residual_wiring: detect_residual_wiring(env, host, None),
            outcome: MemoryUninfectOutcome::Refused(format!(
                "target path identity shifted under lock (locked {}, resolved {})",
                locked_real_path.display(),
                target.real_path().display()
            )),
        };
    }
    let real_path = locked_real_path;
    let real_path_str = real_path.to_string_lossy().to_string();

    // Triage #5 (CW-4.1): Run recovery FIRST under the lock, BEFORE looking up
    // the ledger. Recovery NEVER clears revocation; an Install completed before
    // a crash becomes an owned entry that undo below then removes cleanly.
    if let Err(err) = reconcile_pending_op(env, host, &real_path_str) {
        let outcome = match err {
            ReconcileError::Conflict(m) => MemoryUninfectOutcome::Conflict(m),
            ReconcileError::Refused(m) => MemoryUninfectOutcome::Refused(m),
        };
        return MemoryUninfectHostResult {
            host,
            path: slot_path,
            revoked: true,
            residual_wiring: detect_residual_wiring(env, host, None),
            outcome,
        };
    }

    // Reload ledger and revocation state INSIDE the lock after recovery!
    let state = match load_state_readonly(&env.home, env.xdg_state_home()) {
        Ok(s) => s,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                residual_wiring: detect_residual_wiring(env, host, None),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };

    let Some(entry) = find_slot_ledger_entry(&state, host, &real_path_str) else {
        // No ledger ownership row: inspect safely (never touch unmanaged files!).
        if let SafeTarget::Existing { real_path, .. } = &target {
            match read_utf8_regular(real_path) {
                Ok(raw) => {
                    let residual = detect_residual_wiring(env, host, Some(&raw));
                    let desired_instr = resolved_memory_instructions_path(env)
                        .to_string_lossy()
                        .to_string();
                    let has_unmanaged = match host.format() {
                        SlotFormat::Markdown => match inspect_markdown(&raw) {
                            Ok(i) => i.memory_span.is_some() || i.legacy_span.is_some(),
                            Err(e) => {
                                return MemoryUninfectHostResult {
                                    host,
                                    path: slot_path,
                                    revoked: true,
                                    residual_wiring: residual,
                                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                                }
                            }
                        },
                        SlotFormat::OpencodeJson => {
                            match inspect_opencode_json_with_targets(
                                &raw,
                                &[desired_instr.as_str()],
                            ) {
                                Ok(i) => i.memory_elem_idx.is_some() || i.legacy_elem_idx.is_some(),
                                Err(e) => {
                                    return MemoryUninfectHostResult {
                                        host,
                                        path: slot_path,
                                        revoked: true,
                                        residual_wiring: residual,
                                        outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                                    }
                                }
                            }
                        }
                        SlotFormat::KimiYaml => false,
                    };
                    if has_unmanaged {
                        return MemoryUninfectHostResult {
                            host,
                            path: slot_path,
                            revoked: true,
                            residual_wiring: residual,
                            outcome: MemoryUninfectOutcome::NotOwned,
                        };
                    }
                    return MemoryUninfectHostResult {
                        host,
                        path: slot_path,
                        revoked: true,
                        residual_wiring: residual,
                        outcome: MemoryUninfectOutcome::AlreadyAbsent,
                    };
                }
                Err(e) => {
                    return MemoryUninfectHostResult {
                        host,
                        path: slot_path,
                        revoked: true,
                        residual_wiring: detect_residual_wiring(env, host, None),
                        outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                    }
                }
            }
        }
        return MemoryUninfectHostResult {
            host,
            path: slot_path,
            revoked: true,
            residual_wiring: detect_residual_wiring(env, host, None),
            outcome: MemoryUninfectOutcome::AlreadyAbsent,
        };
    };

    let (current_text, file_mode, file_id) = match target {
        SafeTarget::Missing { .. } => {
            if hooks.fail_post_commit_state {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: detect_residual_wiring(env, host, None),
                    outcome: MemoryUninfectOutcome::Refused(
                        "simulated ledger mutation failure".into(),
                    ),
                };
            }
            if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                st.remove_entry(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            }) {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: detect_residual_wiring(env, host, None),
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                residual_wiring: detect_residual_wiring(env, host, None),
                outcome: MemoryUninfectOutcome::AlreadyAbsent,
            };
        }
        SafeTarget::Existing { real_path, .. } => match read_utf8_regular_with_identity(&real_path)
        {
            Ok(res) => res,
            Err(e) => {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: detect_residual_wiring(env, host, None),
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                }
            }
        },
    };

    let cur_sha = sha256_hex(current_text.as_bytes());
    let expectation = PreCommitExpectation {
        slot_path: slot_path.clone(),
        approved_scope,
        locked_real_path: real_path.clone(),
        expected_existing: Some((cur_sha.clone(), file_id)),
    };

    let undo_plan = match compute_undo_plan(host, &current_text, &entry) {
        Ok(p) => p,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                residual_wiring: detect_residual_wiring(env, host, Some(&current_text)),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };

    match undo_plan {
        UndoPlan::AlreadyAbsent => {
            let residual = detect_residual_wiring(env, host, Some(&current_text));
            if hooks.fail_post_commit_state {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: residual,
                    outcome: MemoryUninfectOutcome::Refused(
                        "simulated ledger mutation failure".into(),
                    ),
                };
            }
            if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                st.remove_entry(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            }) {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: residual,
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }
            MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                residual_wiring: residual,
                outcome: MemoryUninfectOutcome::AlreadyAbsent,
            }
        }
        UndoPlan::Conflict(reason) => {
            let residual = detect_residual_wiring(env, host, Some(&current_text));
            if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                st.mark_entry_conflict(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            }) {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: residual,
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }
            MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                residual_wiring: residual,
                outcome: MemoryUninfectOutcome::Conflict(format!(
                    "{} ({}: {})",
                    reason,
                    real_path.display(),
                    entry.block_id
                )),
            }
        }
        UndoPlan::Unlink => {
            let op_id = next_op_id();
            let pending = PendingOp {
                op_id: op_id.clone(),
                host: host.as_str().to_string(),
                resolved_real_path: entry.resolved_real_path.clone(),
                block_id: entry.block_id.clone(),
                action: PendingAction::Undo,
                pre_write_file_sha256: Some(cur_sha),
                target_post_write_file_sha256: None,
                entry_sha256: entry.entry_sha256.clone(),
                tmp_path: None,
                started_at: Utc::now().to_rfc3339(),
                pending_entry: None,
            };
            if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                st.set_pending_op(pending);
                Ok(())
            }) {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: detect_residual_wiring(env, host, Some(&current_text)),
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }

            if let Err(e) = commit_unlink_verified(&expectation, hooks.before_commit) {
                let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
                    st.clear_pending_op(&op_id);
                    Ok(())
                });
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: detect_residual_wiring(env, host, Some(&current_text)),
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }

            let residual = detect_residual_wiring(env, host, None);
            if hooks.fail_post_commit_state {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: residual,
                    outcome: MemoryUninfectOutcome::Refused(
                        "simulated post-unlink ledger mutation failure".into(),
                    ),
                };
            }
            if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                st.clear_pending_op(&op_id);
                st.remove_entry(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            }) {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: residual,
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }
            MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                residual_wiring: residual,
                outcome: MemoryUninfectOutcome::Removed,
            }
        }
        UndoPlan::Write(restored) => {
            let tmp_path = match next_sibling_tmp_path(&real_path) {
                Ok(p) => p,
                Err(e) => {
                    return MemoryUninfectHostResult {
                        host,
                        path: slot_path,
                        revoked: true,
                        residual_wiring: detect_residual_wiring(env, host, Some(&current_text)),
                        outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                    }
                }
            };

            // Write-ahead BEFORE staging temp file!
            let op_id = next_op_id();
            let pending = PendingOp {
                op_id: op_id.clone(),
                host: host.as_str().to_string(),
                resolved_real_path: entry.resolved_real_path.clone(),
                block_id: entry.block_id.clone(),
                action: PendingAction::Undo,
                pre_write_file_sha256: Some(cur_sha),
                target_post_write_file_sha256: Some(sha256_hex(restored.as_bytes())),
                entry_sha256: entry.entry_sha256.clone(),
                tmp_path: Some(tmp_path.to_string_lossy().to_string()),
                started_at: Utc::now().to_rfc3339(),
                pending_entry: None,
            };
            if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                st.set_pending_op(pending);
                Ok(())
            }) {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: detect_residual_wiring(env, host, Some(&current_text)),
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }

            if let Err(e) = stage_atomic_temp_file(&tmp_path, restored.as_bytes(), file_mode) {
                let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
                    st.clear_pending_op(&op_id);
                    Ok(())
                });
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: detect_residual_wiring(env, host, Some(&current_text)),
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }

            if let Err(e) =
                commit_atomic_rename_verified(&tmp_path, &expectation, hooks.before_commit)
            {
                let _ = mutate_state(&env.home, env.xdg_state_home(), |st| {
                    st.clear_pending_op(&op_id);
                    Ok(())
                });
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: detect_residual_wiring(env, host, Some(&current_text)),
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }

            let residual = detect_residual_wiring(env, host, Some(&restored));
            if hooks.fail_post_commit_state {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: residual,
                    outcome: MemoryUninfectOutcome::Refused(
                        "simulated post-undo ledger mutation failure".into(),
                    ),
                };
            }
            if let Err(e) = mutate_state(&env.home, env.xdg_state_home(), |st| {
                st.clear_pending_op(&op_id);
                st.remove_entry(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            }) {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    residual_wiring: residual,
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }
            MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                residual_wiring: residual,
                outcome: MemoryUninfectOutcome::Removed,
            }
        }
    }
}

fn dry_run_uninfect_host(
    env: &PathEnv,
    host: MemoryHost,
    slot_path: &Path,
    initial_target: &SafeTarget,
) -> MemoryUninfectHostResult {
    let state = match load_state_readonly(&env.home, env.xdg_state_home()) {
        Ok(s) => s,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path.to_path_buf(),
                revoked: false,
                residual_wiring: detect_residual_wiring(env, host, None),
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };
    let real_str = initial_target.real_path().to_string_lossy().to_string();
    let raw_opt = match initial_target {
        SafeTarget::Existing { real_path, .. } => match read_utf8_regular(real_path) {
            Ok(s) => Some(s),
            Err(e) => {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path.to_path_buf(),
                    revoked: false,
                    residual_wiring: detect_residual_wiring(env, host, None),
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                }
            }
        },
        SafeTarget::Missing { .. } => None,
    };
    let residual = detect_residual_wiring(env, host, raw_opt.as_deref());
    let cur_sha = raw_opt.as_deref().map(|s| sha256_hex(s.as_bytes()));

    let mut entry = find_slot_ledger_entry(&state, host, &real_str);
    if let Some(op) = state.pending_op_for(host.as_str(), &real_str) {
        if cur_sha == op.target_post_write_file_sha256 {
            match op.action {
                PendingAction::Undo => entry = None,
                PendingAction::Install | PendingAction::Update => {
                    if let Some(pe) = op.pending_entry.clone() {
                        entry = Some(pe);
                    }
                }
            }
        } else if cur_sha != op.pre_write_file_sha256 {
            return MemoryUninfectHostResult {
                host,
                path: slot_path.to_path_buf(),
                revoked: false,
                residual_wiring: residual,
                outcome: MemoryUninfectOutcome::Conflict(
                    "interrupted write diverged on disk".into(),
                ),
            };
        }
    }

    let Some(entry) = entry else {
        if let Some(raw) = raw_opt.as_deref() {
            let desired_instr = resolved_memory_instructions_path(env)
                .to_string_lossy()
                .to_string();
            let has_unmanaged = match host.format() {
                SlotFormat::Markdown => match inspect_markdown(raw) {
                    Ok(i) => i.memory_span.is_some() || i.legacy_span.is_some(),
                    Err(e) => {
                        return MemoryUninfectHostResult {
                            host,
                            path: slot_path.to_path_buf(),
                            revoked: false,
                            residual_wiring: residual,
                            outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                        }
                    }
                },
                SlotFormat::OpencodeJson => {
                    match inspect_opencode_json_with_targets(raw, &[desired_instr.as_str()]) {
                        Ok(i) => i.memory_elem_idx.is_some() || i.legacy_elem_idx.is_some(),
                        Err(e) => {
                            return MemoryUninfectHostResult {
                                host,
                                path: slot_path.to_path_buf(),
                                revoked: false,
                                residual_wiring: residual,
                                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                            }
                        }
                    }
                }
                SlotFormat::KimiYaml => false,
            };
            if has_unmanaged {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path.to_path_buf(),
                    revoked: false,
                    residual_wiring: residual,
                    outcome: MemoryUninfectOutcome::NotOwned,
                };
            }
        }
        return MemoryUninfectHostResult {
            host,
            path: slot_path.to_path_buf(),
            revoked: false,
            residual_wiring: residual,
            outcome: MemoryUninfectOutcome::AlreadyAbsent,
        };
    };

    let outcome = match raw_opt.as_deref() {
        None => MemoryUninfectOutcome::AlreadyAbsent,
        Some(raw) => match compute_undo_plan(host, raw, &entry) {
            Ok(UndoPlan::Unlink | UndoPlan::Write(_)) => MemoryUninfectOutcome::DryRun,
            Ok(UndoPlan::AlreadyAbsent) => MemoryUninfectOutcome::AlreadyAbsent,
            Ok(UndoPlan::Conflict(msg)) => MemoryUninfectOutcome::Conflict(msg),
            Err(e) => MemoryUninfectOutcome::Refused(e.to_string()),
        },
    };
    MemoryUninfectHostResult {
        host,
        path: slot_path.to_path_buf(),
        revoked: false,
        residual_wiring: residual,
        outcome,
    }
}

fn compute_undo_plan(host: MemoryHost, current: &str, entry: &LedgerEntry) -> Result<UndoPlan> {
    match host.format() {
        SlotFormat::Markdown => plan_markdown_undo(current, entry),
        SlotFormat::OpencodeJson => plan_opencode_undo(current, entry),
        SlotFormat::KimiYaml => bail!("unsupported format for memory-only undo"),
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 3. Read-only memory-only verify + residual wiring detection
// ───────────────────────────────────────────────────────────────────────────

/// Strictly read-only verification per host. Never creates directories, lock
/// files, state files, or target modifications.
pub fn verify_memory_only(env: &PathEnv, hosts: &[MemoryHost]) -> Result<MemoryVerifyReport> {
    let state = load_state_readonly(&env.home, env.xdg_state_home())?;
    let mut results = Vec::with_capacity(hosts.len());
    for &host in hosts {
        results.push(verify_one_host(env, host, &state));
    }
    let clean = results
        .iter()
        .all(|h| h.status == VerifyStatus::Configured && h.up_to_date);
    Ok(MemoryVerifyReport {
        schema_version: state::STATE_SCHEMA_VERSION,
        mode: "memory-only",
        clean,
        hosts: results,
    })
}

/// Compute the resolved read-scope memory paths the memory-only pointer
/// exposes to an agent (strictly read-only; canonicalizes each reported
/// directory independently; never creates files or dirs).
pub fn resolved_memory_paths(env: &PathEnv) -> Vec<String> {
    resolved_memory_path_bufs(&env.makakoo_home)
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect()
}

/// Compute the paths that persist on disk after `makakoo uninfect --memory-only`
/// (saved shared-memory directories plus the durable HOME-scoped revocation
/// state file; strictly read-only).
pub fn resolved_persists_after_disconnect(env: &PathEnv) -> Vec<String> {
    let mut paths = resolved_memory_paths(env);
    let state_file = state::state_file_path(&env.home, env.xdg_state_home());
    let resolved_state = canonicalize_best_effort(&state_file)
        .to_string_lossy()
        .to_string();
    if !paths.contains(&resolved_state) {
        paths.push(resolved_state);
    }
    paths
}

fn canonicalized_extracted_paths(text: &str) -> Option<Vec<String>> {
    extract_memory_paths_from_pointer(text).map(|ps| {
        ps.into_iter()
            .map(|p| canonicalize_best_effort(&p).to_string_lossy().to_string())
            .collect()
    })
}

/// Public helper for drift audit to inspect a single memory-only host using the
/// exact same full-block SHA-256 and relocation checks.
pub fn verify_one_host(
    env: &PathEnv,
    host: MemoryHost,
    state: &MemoryInfectState,
) -> MemoryVerifyHostResult {
    let slot_path = host.resolve_slot_path(env);
    let path_str = slot_path.to_string_lossy().to_string();
    let best_effort_slot_path = canonicalize_best_effort(&slot_path)
        .to_string_lossy()
        .to_string();
    let format = host.verify_format();
    let present = host.is_present(env);
    let revoked = state.is_revoked(host.as_str());
    let block_id = host.block_id().to_string();
    let desired_instr_str = if host == MemoryHost::OpenCode {
        Some(
            resolved_memory_instructions_path(env)
                .to_string_lossy()
                .to_string(),
        )
    } else {
        None
    };
    let memory_paths = resolved_memory_paths(env);
    let persists_after_disconnect = resolved_persists_after_disconnect(env);

    let build = |status: VerifyStatus,
                 resolved_slot: String,
                 up_to_date: bool,
                 installed_memory_paths: Option<Vec<String>>,
                 legacy_block_present: bool,
                 residual_wiring: Vec<String>,
                 reason: Option<String>| MemoryVerifyHostResult {
        host: host.as_str().to_string(),
        status,
        slot_path: resolved_slot,
        format,
        entry: block_id.clone(),
        instruction_file: desired_instr_str.clone(),
        up_to_date,
        memory_paths: memory_paths.clone(),
        installed_memory_paths,
        persists_after_disconnect: persists_after_disconnect.clone(),
        legacy_block_present,
        residual_wiring,
        reason,
        path: path_str.clone(),
        revoked,
    };

    // Decision D15 (Triage #6): Codex memory is unsupported in v1. Still report
    // `legacyBlockPresent` when an owned CW-4.1 block remains on disk.
    if !host.is_supported_v1() {
        let mut legacy_block_present = false;
        let mut slot_raw_for_residual: Option<String> = None;
        for le in state.entries_for_host(host.as_str()) {
            let p = Path::new(&le.resolved_real_path);
            if let Ok(raw) = read_utf8_regular(p) {
                if inspect_markdown(&raw)
                    .map(|i| i.memory_span.is_some())
                    .unwrap_or(false)
                {
                    legacy_block_present = true;
                }
                if slot_raw_for_residual.is_none() {
                    slot_raw_for_residual = Some(raw);
                }
            }
        }
        if slot_raw_for_residual.is_none() {
            if let Ok(raw) = read_utf8_regular(&slot_path) {
                slot_raw_for_residual = Some(raw);
            }
        }
        let residual = detect_residual_wiring(env, host, slot_raw_for_residual.as_deref());
        return build(
            VerifyStatus::Unsupported,
            best_effort_slot_path,
            false,
            None,
            legacy_block_present,
            residual,
            Some(CODEX_UNSUPPORTED_REASON.to_string()),
        );
    }

    let approved_scope = match host.approved_scope(env) {
        Ok(s) => s,
        Err(e) => {
            return build(
                VerifyStatus::Refused,
                best_effort_slot_path,
                false,
                None,
                false,
                detect_residual_wiring(env, host, None),
                Some(e.to_string()),
            );
        }
    };

    let target = match resolve_safe_target(&slot_path, &approved_scope) {
        Ok(t) => t,
        Err(e) => {
            return build(
                VerifyStatus::Refused,
                best_effort_slot_path,
                false,
                None,
                false,
                detect_residual_wiring(env, host, None),
                Some(e.to_string()),
            );
        }
    };

    // Triage #5: refuse shared destinations matching another host's slot or ledger.
    if let Err(e) = check_not_shared_with_other_host(env, host, target.real_path(), state) {
        return build(
            VerifyStatus::Refused,
            target.real_path().to_string_lossy().to_string(),
            false,
            None,
            false,
            detect_residual_wiring(env, host, None),
            Some(e.to_string()),
        );
    }

    let real_path_str = target.real_path().to_string_lossy().to_string();
    let mut effective_ledger = find_slot_ledger_entry(state, host, &real_path_str);

    // Check pending crash op read-only without modifying disk.
    if let Some(pending) = state.pending_op_for(host.as_str(), &real_path_str) {
        if let Some(ref tmp) = pending.tmp_path {
            if let Err(e) = validate_pending_tmp_path(Path::new(tmp), target.real_path()) {
                return build(
                    VerifyStatus::Refused,
                    real_path_str,
                    false,
                    None,
                    false,
                    detect_residual_wiring(env, host, None),
                    Some(e.to_string()),
                );
            }
        }
        let cur_sha = match &target {
            SafeTarget::Existing { real_path, .. } => read_regular_file_bytes(real_path)
                .ok()
                .map(|b| sha256_hex(&b)),
            SafeTarget::Missing { .. } => None,
        };
        if cur_sha == pending.target_post_write_file_sha256 {
            match pending.action {
                PendingAction::Undo => effective_ledger = None,
                PendingAction::Install | PendingAction::Update => {
                    if let Some(pe) = pending.pending_entry.clone() {
                        effective_ledger = Some(pe);
                    }
                }
            }
        } else if cur_sha != pending.pre_write_file_sha256 {
            return build(
                VerifyStatus::Conflict,
                real_path_str,
                false,
                None,
                false,
                detect_residual_wiring(env, host, None),
                Some("interrupted write diverged on disk".into()),
            );
        }
    }

    let raw = match &target {
        SafeTarget::Missing { .. } => {
            let residual = detect_residual_wiring(env, host, None);
            return build(
                if revoked {
                    VerifyStatus::Revoked
                } else {
                    VerifyStatus::Missing
                },
                real_path_str,
                false,
                None,
                false,
                residual,
                if revoked {
                    Some("host memory is revoked".into())
                } else if !present {
                    Some("host is absent".into())
                } else {
                    Some("slot file does not exist".into())
                },
            );
        }
        SafeTarget::Existing { real_path, .. } => match read_utf8_regular(real_path) {
            Ok(s) => s,
            Err(e) => {
                return build(
                    VerifyStatus::Refused,
                    real_path_str,
                    false,
                    None,
                    false,
                    detect_residual_wiring(env, host, None),
                    Some(e.to_string()),
                );
            }
        },
    };

    let residual_wiring = detect_residual_wiring(env, host, Some(&raw));

    let owned_oc_str = effective_ledger
        .as_ref()
        .and_then(|le| decode_opencode_entry_string(&le.entry_bytes));
    let (found_memory_slice, md_span, oc_insp, has_legacy) = match host.format() {
        SlotFormat::Markdown => match inspect_markdown(&raw) {
            Ok(i) => (
                i.memory_span.map(|(s, e)| &raw[s..e]),
                i.memory_span,
                None,
                i.legacy_span.is_some(),
            ),
            Err(e) => {
                return build(
                    VerifyStatus::Refused,
                    real_path_str,
                    false,
                    None,
                    false,
                    residual_wiring,
                    Some(e.to_string()),
                );
            }
        },
        SlotFormat::OpencodeJson => {
            let mut targets: Vec<&str> = Vec::new();
            if let Some(ref d) = desired_instr_str {
                targets.push(d.as_str());
            }
            if let Some(ref os) = owned_oc_str {
                if !targets.contains(&os.as_str()) {
                    targets.push(os.as_str());
                }
            }
            match inspect_opencode_json_with_targets(&raw, &targets) {
                Ok(i) => {
                    let slice = i
                        .instructions_array
                        .as_ref()
                        .and_then(|arr| i.memory_elem_idx.map(|idx| &arr.elements[idx]))
                        .map(|el| &raw[el.start..el.end]);
                    let has_legacy = i.legacy_elem_idx.is_some();
                    (slice, None, Some(i), has_legacy)
                }
                Err(e) => {
                    return build(
                        VerifyStatus::Refused,
                        real_path_str,
                        false,
                        None,
                        false,
                        residual_wiring,
                        Some(e.to_string()),
                    );
                }
            }
        }
        SlotFormat::KimiYaml => {
            return build(
                VerifyStatus::Refused,
                real_path_str,
                false,
                None,
                false,
                residual_wiring,
                Some("unsupported format".into()),
            );
        }
    };

    if let Some(le) = effective_ledger.as_ref() {
        let in_place_tampered = oc_insp
            .as_ref()
            .and_then(|insp| detect_opencode_in_place_tamper(&raw, insp, le));

        // A revoked host whose owned block still remains on disk MUST be
        // reported as `revoked-block-present` (never `configured` / `clean`).
        if revoked && (found_memory_slice.is_some() || in_place_tampered.is_some()) {
            return build(
                VerifyStatus::RevokedBlockPresent,
                real_path_str,
                false,
                None,
                oc_insp
                    .as_ref()
                    .is_some_and(|i| i.memory_elem_is_legacy_tag),
                residual_wiring,
                Some("host is revoked but owned memory block still remains on disk".into()),
            );
        }
        if le.state == LedgerEntryState::Conflict {
            return build(
                VerifyStatus::Conflict,
                real_path_str,
                false,
                None,
                false,
                residual_wiring,
                Some("ledger entry is marked conflict".into()),
            );
        }
        match found_memory_slice {
            Some(slice) if sha256_hex(slice.as_bytes()) == le.entry_sha256 => {
                // Also verify the block was not relocated.
                let relocated = match host.format() {
                    SlotFormat::Markdown => {
                        md_span.and_then(|sp| detect_markdown_relocation(&raw, sp, le))
                    }
                    SlotFormat::OpencodeJson => oc_insp
                        .as_ref()
                        .and_then(|insp| detect_opencode_relocation(&raw, insp, le)),
                    SlotFormat::KimiYaml => None,
                };
                if let Some(reason) = relocated {
                    return build(
                        VerifyStatus::Conflict,
                        real_path_str,
                        false,
                        None,
                        false,
                        residual_wiring,
                        Some(reason),
                    );
                }

                // Triage #7 (Codex P2-7): compare installed pointer against
                // currently desired pointer; distinguish installedMemoryPaths
                // from proposed memoryPaths and never report upToDate/clean
                // when they differ.
                match host.format() {
                    SlotFormat::Markdown => {
                        let desired_entry = render_memory_markdown_entry(
                            &render_memory_only_pointer_body_for_env(env),
                        );
                        let is_up_to_date = slice == desired_entry;
                        let installed_paths = canonicalized_extracted_paths(slice).or_else(|| {
                            if is_up_to_date {
                                Some(memory_paths.clone())
                            } else {
                                None
                            }
                        });
                        build(
                            VerifyStatus::Configured,
                            real_path_str,
                            is_up_to_date,
                            installed_paths,
                            false,
                            residual_wiring,
                            if is_up_to_date {
                                None
                            } else {
                                Some(
                                    "installed memory pointer differs from current MAKAKOO_HOME"
                                        .into(),
                                )
                            },
                        )
                    }
                    SlotFormat::OpencodeJson => {
                        if oc_insp
                            .as_ref()
                            .is_some_and(|i| i.memory_elem_is_legacy_tag)
                        {
                            let installed_paths = decode_opencode_entry_string(slice)
                                .as_deref()
                                .and_then(canonicalized_extracted_paths);
                            return build(
                                VerifyStatus::Configured,
                                real_path_str,
                                false,
                                installed_paths,
                                true,
                                residual_wiring,
                                Some(
                                    "legacy CW-4.1 inline OpenCode entry; re-infect to migrate to instruction file path"
                                        .into(),
                                ),
                            );
                        }
                        let Some(installed_instr_str) = decode_opencode_entry_string(slice) else {
                            return build(
                                VerifyStatus::Refused,
                                real_path_str,
                                false,
                                None,
                                false,
                                residual_wiring,
                                Some("cannot decode OpenCode instructions entry string".into()),
                            );
                        };
                        let installed_instr_path = PathBuf::from(&installed_instr_str);
                        match fs::symlink_metadata(&installed_instr_path) {
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                return build(
                                    VerifyStatus::Missing,
                                    real_path_str,
                                    false,
                                    None,
                                    false,
                                    residual_wiring,
                                    Some(format!(
                                        "referenced instruction file {} is missing",
                                        installed_instr_path.display()
                                    )),
                                );
                            }
                            Ok(meta)
                                if meta.file_type().is_symlink() || !meta.file_type().is_file() =>
                            {
                                return build(
                                    VerifyStatus::Refused,
                                    real_path_str,
                                    false,
                                    None,
                                    false,
                                    residual_wiring,
                                    Some(format!(
                                        "refusing non-regular or symlinked instruction file {}",
                                        installed_instr_path.display()
                                    )),
                                );
                            }
                            Err(e) => {
                                return build(
                                    VerifyStatus::Refused,
                                    real_path_str,
                                    false,
                                    None,
                                    false,
                                    residual_wiring,
                                    Some(format!(
                                        "cannot inspect instruction file {}: {e}",
                                        installed_instr_path.display()
                                    )),
                                );
                            }
                            Ok(_) => {}
                        }
                        let installed_body = match read_utf8_regular(&installed_instr_path) {
                            Ok(s) => s,
                            Err(e) => {
                                return build(
                                    VerifyStatus::Refused,
                                    real_path_str,
                                    false,
                                    None,
                                    false,
                                    residual_wiring,
                                    Some(e.to_string()),
                                );
                            }
                        };
                        let file_le = state.find_entry(
                            host.as_str(),
                            &installed_instr_str,
                            MEMORY_INSTRUCTIONS_FILE_BLOCK_ID,
                        );
                        match file_le {
                            Some(fle)
                                if fle.state == LedgerEntryState::Conflict
                                    || sha256_hex(installed_body.as_bytes())
                                        != fle.entry_sha256 =>
                            {
                                return build(
                                    VerifyStatus::Conflict,
                                    real_path_str,
                                    false,
                                    None,
                                    false,
                                    residual_wiring,
                                    Some(format!(
                                        "owned instruction file {} was modified by user",
                                        installed_instr_path.display()
                                    )),
                                );
                            }
                            None => {
                                return build(
                                    VerifyStatus::NotOwned,
                                    real_path_str,
                                    false,
                                    None,
                                    false,
                                    residual_wiring,
                                    Some(format!(
                                        "referenced instruction file {} lacks ownership ledger entry",
                                        installed_instr_path.display()
                                    )),
                                );
                            }
                            Some(_) => {}
                        }

                        let desired_body =
                            format!("{}\n", render_memory_only_pointer_body_for_env(env));
                        let is_up_to_date = desired_instr_str.as_deref()
                            == Some(installed_instr_str.as_str())
                            && installed_body == desired_body;
                        let installed_paths = canonicalized_extracted_paths(&installed_body)
                            .or_else(|| {
                                if is_up_to_date {
                                    Some(memory_paths.clone())
                                } else {
                                    None
                                }
                            });
                        build(
                            VerifyStatus::Configured,
                            real_path_str,
                            is_up_to_date,
                            installed_paths,
                            false,
                            residual_wiring,
                            if is_up_to_date {
                                None
                            } else {
                                Some(
                                    "installed instruction file differs from current MAKAKOO_HOME"
                                        .into(),
                                )
                            },
                        )
                    }
                    SlotFormat::KimiYaml => build(
                        VerifyStatus::Refused,
                        real_path_str,
                        false,
                        None,
                        false,
                        residual_wiring,
                        Some("unsupported format".into()),
                    ),
                }
            }
            Some(_) => build(
                VerifyStatus::Conflict,
                real_path_str,
                false,
                None,
                false,
                residual_wiring,
                Some("owned memory block was modified by user".into()),
            ),
            None => {
                // Check if OpenCode entry bytes were relocated or modified in place.
                if let Some(reason) = in_place_tampered {
                    return build(
                        VerifyStatus::Conflict,
                        real_path_str,
                        false,
                        None,
                        false,
                        residual_wiring,
                        Some(reason),
                    );
                }
                if let Some(ref insp) = oc_insp {
                    if let Some(reason) = detect_opencode_relocation(&raw, insp, le) {
                        return build(
                            VerifyStatus::Conflict,
                            real_path_str,
                            false,
                            None,
                            false,
                            residual_wiring,
                            Some(reason),
                        );
                    }
                }
                build(
                    if revoked {
                        VerifyStatus::Revoked
                    } else {
                        VerifyStatus::Missing
                    },
                    real_path_str,
                    false,
                    None,
                    false,
                    residual_wiring,
                    Some(if revoked {
                        "host memory is revoked".into()
                    } else {
                        "owned memory block is absent from file".into()
                    }),
                )
            }
        }
    } else if found_memory_slice.is_some() || has_legacy {
        build(
            VerifyStatus::NotOwned,
            real_path_str,
            false,
            None,
            false,
            residual_wiring,
            Some("memory/bootstrap block exists without ownership ledger entry".into()),
        )
    } else {
        build(
            if revoked {
                VerifyStatus::Revoked
            } else {
                VerifyStatus::Missing
            },
            real_path_str,
            false,
            None,
            false,
            residual_wiring,
            if revoked {
                Some("host memory is revoked".into())
            } else {
                None
            },
        )
    }
}

/// Detect legacy/external Makakoo wiring that revocation intentionally never
/// deletes, so `verify` and `uninfect` surface it clearly (Triage #2).
fn detect_residual_wiring(env: &PathEnv, host: MemoryHost, slot_raw: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(raw) = slot_raw {
        let has_legacy = match host.format() {
            SlotFormat::Markdown => inspect_markdown(raw)
                .map(|i| i.legacy_span.is_some())
                .unwrap_or_else(|_| raw.contains("harvey:infect-global")),
            SlotFormat::OpencodeJson => inspect_opencode_json(raw)
                .map(|i| i.legacy_elem_idx.is_some())
                .unwrap_or(false),
            SlotFormat::KimiYaml => false,
        };
        if has_legacy {
            out.push("legacy-bootstrap-present".to_string());
        }
    }
    if host == MemoryHost::Codex {
        let cfg = MemoryHost::codex_config_toml_path(env);
        if let Ok(bytes) = read_regular_file_bytes(&cfg) {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                if let Ok(doc) = text.parse::<toml_edit::DocumentMut>() {
                    if doc
                        .get("model_instructions_file")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
                    {
                        out.push("codex-model-instructions-present".to_string());
                    }
                }
            }
        }
    }
    out
}

// ───────────────────────────────────────────────────────────────────────────
// Helpers & crash recovery
// ───────────────────────────────────────────────────────────────────────────

enum ReconcileError {
    Conflict(String),
    Refused(String),
}

fn read_utf8_regular(real_path: &Path) -> Result<String> {
    let bytes = read_regular_file_bytes(real_path)?;
    String::from_utf8(bytes)
        .map_err(|e| anyhow::anyhow!("non-UTF-8 file {}: {e}", real_path.display()))
}

fn read_utf8_regular_with_identity(
    real_path: &Path,
) -> Result<(String, u32, Option<FileIdentity>)> {
    let (bytes, mode, id) = read_regular_file_with_identity(real_path)?;
    let text = String::from_utf8(bytes)
        .map_err(|e| anyhow::anyhow!("non-UTF-8 file {}: {e}", real_path.display()))?;
    Ok((text, mode, id))
}

fn next_op_id() -> String {
    let seq = OP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("op-{}-{nanos}-{seq}", std::process::id())
}

/// Reconcile any leftover `pendingOp` from an interrupted previous write on
/// `(host, resolved_real_path)` (Triage #5).
///
/// Safety invariants:
/// - Validates `tmpPath` strictly (same dir as target, matching
///   `.<basename>.makakoo.<pid>.<uuid>.tmp`, regular file, not a symlink)
///   and checks the target hash BEFORE unlinking any temp file.
/// - NEVER clears a revocation; revocation is authoritative and separate from
///   the ownership ledger.
fn reconcile_pending_op(
    env: &PathEnv,
    host: MemoryHost,
    resolved_real_path: &str,
) -> std::result::Result<(), ReconcileError> {
    let state = load_state_readonly(&env.home, env.xdg_state_home())
        .map_err(|e| ReconcileError::Refused(e.to_string()))?;
    let Some(op) = state
        .pending_op_for(host.as_str(), resolved_real_path)
        .cloned()
    else {
        return Ok(());
    };

    let real_path = PathBuf::from(resolved_real_path);

    // Validate pending tmpPath BEFORE touching anything on disk.
    if let Some(ref tmp) = op.tmp_path {
        validate_pending_tmp_path(Path::new(tmp), &real_path)
            .map_err(|e| ReconcileError::Refused(e.to_string()))?;
    }

    // Inspect target safely via symlink_metadata + O_NOFOLLOW|O_NONBLOCK (never `.exists()`).
    let current_sha = match fs::symlink_metadata(&real_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(ReconcileError::Refused(format!(
                    "refusing non-regular or symlinked target {} during crash recovery",
                    real_path.display()
                )));
            }
            let bytes = read_regular_file_bytes(&real_path)
                .map_err(|e| ReconcileError::Refused(e.to_string()))?;
            Some(sha256_hex(&bytes))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(ReconcileError::Refused(format!(
                "cannot inspect {} during crash recovery: {e}",
                real_path.display()
            )))
        }
    };

    // Safe to unlink validated sibling temp file now that validation + target hash read succeeded.
    if let Some(ref tmp) = op.tmp_path {
        safe_unlink_pending_tmp(Path::new(tmp), &real_path)
            .map_err(|e| ReconcileError::Refused(e.to_string()))?;
    }

    if current_sha == op.target_post_write_file_sha256 {
        // Rename/unlink completed before crash -> commit ownership ledger.
        // CRITICAL (Triage #5): recovery NEVER clears revocation!
        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.clear_pending_op(&op.op_id);
            match op.action {
                PendingAction::Undo => {
                    st.remove_entry(&op.host, &op.resolved_real_path, &op.block_id);
                }
                PendingAction::Install | PendingAction::Update => {
                    if let Some(entry) = op.pending_entry.clone() {
                        if entry.host == MemoryHost::OpenCode.as_str()
                            && entry.block_id == MEMORY_OPENCODE_BLOCK_ID
                        {
                            st.remove_entry(
                                &entry.host,
                                &entry.resolved_real_path,
                                MEMORY_OPENCODE_LEGACY_BLOCK_ID,
                            );
                        }
                        st.upsert_entry(entry);
                    }
                }
            }
            Ok(())
        })
        .map_err(|e| ReconcileError::Refused(e.to_string()))?;
        Ok(())
    } else if current_sha == op.pre_write_file_sha256 {
        // Crash occurred before rename/unlink -> clear pendingOp cleanly.
        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.clear_pending_op(&op.op_id);
            Ok(())
        })
        .map_err(|e| ReconcileError::Refused(e.to_string()))?;
        Ok(())
    } else {
        // External modification happened -> mark conflict and refuse.
        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.clear_pending_op(&op.op_id);
            st.mark_entry_conflict(&op.host, &op.resolved_real_path, &op.block_id);
            Ok(())
        })
        .map_err(|e| ReconcileError::Refused(e.to_string()))?;
        Err(ReconcileError::Conflict(format!(
            "crash recovery detected external modification on {} ({})",
            resolved_real_path, op.block_id
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_isolated_env() -> (TempDir, PathEnv) {
        let tmp = TempDir::new().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        let mh = root.join("makakoo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&mh).unwrap();
        (tmp, PathEnv::isolated(home, mh))
    }

    #[test]
    fn crash_recovery_validates_tmp_path_never_unlinks_unrelated_and_preserves_revocation() {
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        let claude_md = env.home.join(".claude/CLAUDE.md");
        fs::write(&claude_md, "# Original\n").unwrap();

        let r1 = infect_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        assert_eq!(r1.results[0].outcome, MemoryInfectOutcome::Installed);
        let real_path = fs::canonicalize(&claude_md).unwrap();
        let real_str = real_path.to_string_lossy().to_string();
        let saved_entry = load_state_readonly(&env.home, env.xdg_state_home())
            .unwrap()
            .find_entry("claude", &real_str, MemoryHost::Claude.block_id())
            .unwrap()
            .clone();

        // Codex P1 #2: Corrupt pendingOp naming an unrelated file as tmpPath MUST NOT delete it.
        let victim = env.home.join("unrelated-user-file.txt");
        fs::write(&victim, "precious user data").unwrap();
        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.set_pending_op(PendingOp {
                op_id: "op-corrupt-tmp".into(),
                host: "claude".into(),
                resolved_real_path: real_str.clone(),
                block_id: MemoryHost::Claude.block_id().into(),
                action: PendingAction::Install,
                pre_write_file_sha256: saved_entry.pre_write_file_sha256.clone(),
                target_post_write_file_sha256: Some(saved_entry.post_write_file_sha256.clone()),
                entry_sha256: saved_entry.entry_sha256.clone(),
                tmp_path: Some(victim.to_string_lossy().to_string()),
                started_at: Utc::now().to_rfc3339(),
                pending_entry: Some(saved_entry.clone()),
            });
            Ok(())
        })
        .unwrap();

        let err = reconcile_pending_op(&env, MemoryHost::Claude, &real_str);
        assert!(
            matches!(err, Err(ReconcileError::Refused(_))),
            "corrupt tmpPath must fail closed with Refused"
        );
        assert!(
            victim.exists() && fs::read_to_string(&victim).unwrap() == "precious user data",
            "unrelated file must NEVER be unlinked by crash recovery"
        );

        // 1. Valid sibling tmpPath + post-rename crash while host is revoked:
        //    recovery commits ownership entry AND MUST PRESERVE revocation (Triage #5)!
        let valid_tmp = next_sibling_tmp_path(&real_path).unwrap();
        fs::write(&valid_tmp, b"tmp").unwrap();
        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.entries.clear();
            st.set_revoked("claude", "user-revoked-later");
            st.set_pending_op(PendingOp {
                op_id: "op-post".into(),
                host: "claude".into(),
                resolved_real_path: real_str.clone(),
                block_id: MemoryHost::Claude.block_id().into(),
                action: PendingAction::Install,
                pre_write_file_sha256: saved_entry.pre_write_file_sha256.clone(),
                target_post_write_file_sha256: Some(saved_entry.post_write_file_sha256.clone()),
                entry_sha256: saved_entry.entry_sha256.clone(),
                tmp_path: Some(valid_tmp.to_string_lossy().to_string()),
                started_at: Utc::now().to_rfc3339(),
                pending_entry: Some(saved_entry.clone()),
            });
            Ok(())
        })
        .unwrap();

        assert!(reconcile_pending_op(&env, MemoryHost::Claude, &real_str).is_ok());
        assert!(
            !valid_tmp.exists(),
            "validated sibling tmp file must be cleaned up"
        );
        let st_after_post = load_state_readonly(&env.home, env.xdg_state_home()).unwrap();
        assert!(st_after_post.pending_ops.is_empty());
        assert!(
            st_after_post.is_revoked("claude"),
            "crash recovery MUST NEVER clear an existing revocation"
        );
        assert!(st_after_post
            .find_entry("claude", &real_str, MemoryHost::Claude.block_id())
            .is_some());

        // 2. Pre-rename crash: disk matches pre_write_file_sha256.
        let cur_sha = sha256_hex(&fs::read(&real_path).unwrap());
        let valid_tmp2 = next_sibling_tmp_path(&real_path).unwrap();
        fs::write(&valid_tmp2, b"tmp2").unwrap();
        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.set_pending_op(PendingOp {
                op_id: "op-pre".into(),
                host: "claude".into(),
                resolved_real_path: real_str.clone(),
                block_id: MemoryHost::Claude.block_id().into(),
                action: PendingAction::Update,
                pre_write_file_sha256: Some(cur_sha.clone()),
                target_post_write_file_sha256: Some("0000".into()),
                entry_sha256: saved_entry.entry_sha256.clone(),
                tmp_path: Some(valid_tmp2.to_string_lossy().to_string()),
                started_at: Utc::now().to_rfc3339(),
                pending_entry: None,
            });
            Ok(())
        })
        .unwrap();
        assert!(reconcile_pending_op(&env, MemoryHost::Claude, &real_str).is_ok());
        assert!(!valid_tmp2.exists());
        assert!(load_state_readonly(&env.home, env.xdg_state_home())
            .unwrap()
            .pending_ops
            .is_empty());

        // 3. Diverged external modification: matches neither pre nor post -> Conflict.
        let valid_tmp3 = next_sibling_tmp_path(&real_path).unwrap();
        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.set_pending_op(PendingOp {
                op_id: "op-div".into(),
                host: "claude".into(),
                resolved_real_path: real_str.clone(),
                block_id: MemoryHost::Claude.block_id().into(),
                action: PendingAction::Update,
                pre_write_file_sha256: Some("1111".into()),
                target_post_write_file_sha256: Some("2222".into()),
                entry_sha256: saved_entry.entry_sha256.clone(),
                tmp_path: Some(valid_tmp3.to_string_lossy().to_string()),
                started_at: Utc::now().to_rfc3339(),
                pending_entry: None,
            });
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            reconcile_pending_op(&env, MemoryHost::Claude, &real_str),
            Err(ReconcileError::Conflict(_))
        ));
        let st_div = load_state_readonly(&env.home, env.xdg_state_home()).unwrap();
        assert!(st_div.pending_ops.is_empty());
        assert_eq!(
            st_div
                .find_entry("claude", &real_str, MemoryHost::Claude.block_id())
                .unwrap()
                .state,
            LedgerEntryState::Conflict
        );
    }

    #[test]
    fn first_install_crash_before_ledger_commit_then_uninfect_recovers_and_removes_block() {
        // Codex P1 #3 minimal case: crash after first install rename before ledger commit,
        // then revoke via uninfect -> must recover ownership, remove block, and stay revoked!
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        let claude_md = env.home.join(".claude/CLAUDE.md");
        fs::write(&claude_md, "# Original\n").unwrap();

        let crash_hooks = OperationHooks {
            abort_after_rename: true,
            ..Default::default()
        };
        let r_crash = infect_memory_only_with_hooks(
            &env,
            &[MemoryHost::Claude],
            false,
            RevocationPolicy::ExplicitUserOptIn,
            &crash_hooks,
        )
        .unwrap();
        assert!(matches!(
            r_crash.results[0].outcome,
            MemoryInfectOutcome::Refused(_)
        ));
        // File has our installed block on disk, ledger has NO committed entry yet, only pendingOp.
        assert!(fs::read_to_string(&claude_md)
            .unwrap()
            .contains("makakoo:infect-memory"));
        let st_mid = load_state_readonly(&env.home, env.xdg_state_home()).unwrap();
        assert!(st_mid.entries.is_empty());
        assert_eq!(st_mid.pending_ops.len(), 1);

        // Now user runs uninfect -> must reconcile first under lock, recover ownership,
        // remove the block byte-exact, and keep claude revoked!
        let r_undo = uninfect_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        assert_eq!(r_undo.results[0].outcome, MemoryUninfectOutcome::Removed);
        assert!(r_undo.results[0].revoked);
        assert_eq!(fs::read_to_string(&claude_md).unwrap(), "# Original\n");
        let st_after = load_state_readonly(&env.home, env.xdg_state_home()).unwrap();
        assert!(st_after.is_revoked("claude"));
        assert!(st_after.entries.is_empty());
        assert!(st_after.pending_ops.is_empty());
    }

    #[test]
    fn write_ahead_crash_before_staging_leaves_zero_orphan_temp_files() {
        // Codex P1 #2: pendingOp recorded BEFORE staging temp file.
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        let claude_md = env.home.join(".claude/CLAUDE.md");
        fs::write(&claude_md, "# Original\n").unwrap();

        let crash_hooks = OperationHooks {
            abort_before_stage: true,
            ..Default::default()
        };
        let r = infect_memory_only_with_hooks(
            &env,
            &[MemoryHost::Claude],
            false,
            RevocationPolicy::ExplicitUserOptIn,
            &crash_hooks,
        )
        .unwrap();
        assert!(matches!(
            r.results[0].outcome,
            MemoryInfectOutcome::Refused(_)
        ));

        // PendingOp IS recorded, and NO temp file exists in ~/.claude!
        let st = load_state_readonly(&env.home, env.xdg_state_home()).unwrap();
        assert_eq!(st.pending_ops.len(), 1);
        let dir_entries: Vec<String> = fs::read_dir(env.home.join(".claude"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(dir_entries, vec!["CLAUDE.md"]);
    }

    #[test]
    fn pre_commit_hook_aborts_on_concurrent_user_save_or_inode_swap_without_overwriting() {
        // Codex P1 #6: a user save after staging must NOT be overwritten by rename.
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        let claude_md = env.home.join(".claude/CLAUDE.md");
        fs::write(&claude_md, "# Original\n").unwrap();

        // 1. Concurrent in-place user edit between staging and rename.
        let hook_edit = |path: &Path| {
            fs::write(path, "# User saved new content right before rename!\n").unwrap();
        };
        let hooks = OperationHooks {
            before_commit: Some(&hook_edit),
            ..Default::default()
        };
        let r = infect_memory_only_with_hooks(
            &env,
            &[MemoryHost::Claude],
            false,
            RevocationPolicy::ExplicitUserOptIn,
            &hooks,
        )
        .unwrap();
        assert!(
            matches!(r.results[0].outcome, MemoryInfectOutcome::Refused(_)),
            "concurrent user save before rename must abort: {:?}",
            r.results[0].outcome
        );
        assert_eq!(
            fs::read_to_string(&claude_md).unwrap(),
            "# User saved new content right before rename!\n"
        );

        // 2. Concurrent atomic editor replace (different inode, even with identical bytes).
        #[cfg(unix)]
        {
            fs::write(&claude_md, "# Same bytes\n").unwrap();
            let hook_swap = |path: &Path| {
                let tmp = path.parent().unwrap().join(".editor-swap");
                fs::write(&tmp, "# Same bytes\n").unwrap();
                fs::rename(&tmp, path).unwrap();
            };
            let hooks2 = OperationHooks {
                before_commit: Some(&hook_swap),
                ..Default::default()
            };
            let r2 = infect_memory_only_with_hooks(
                &env,
                &[MemoryHost::Claude],
                false,
                RevocationPolicy::ExplicitUserOptIn,
                &hooks2,
            )
            .unwrap();
            assert!(
                matches!(r2.results[0].outcome, MemoryInfectOutcome::Refused(ref m) if m.contains("inode")),
                "inode replacement before rename must abort: {:?}",
                r2.results[0].outcome
            );
            assert_eq!(fs::read_to_string(&claude_md).unwrap(), "# Same bytes\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_retarget_between_lock_and_reresolve_is_refused_without_mutating_new_target() {
        // Lope HIGH/MEDIUM: slot symlink retargeted between initial lock and inside-lock resolve.
        let (_tmp, env) = make_isolated_env();
        let claude_dir = env.home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let target_a = claude_dir.join("real-a.md");
        let target_b = claude_dir.join("real-b.md");
        fs::write(&target_a, "# Target A\n").unwrap();
        fs::write(&target_b, "# Target B\n").unwrap();
        let slot = claude_dir.join("CLAUDE.md");
        std::os::unix::fs::symlink(&target_a, &slot).unwrap();

        let slot_clone = slot.clone();
        let target_b_clone = target_b.clone();
        let retarget = move |_locked: &Path| {
            fs::remove_file(&slot_clone).unwrap();
            std::os::unix::fs::symlink(&target_b_clone, &slot_clone).unwrap();
        };
        let hooks = OperationHooks {
            after_lock_before_reresolve: Some(&retarget),
            ..Default::default()
        };
        let r = infect_memory_only_with_hooks(
            &env,
            &[MemoryHost::Claude],
            false,
            RevocationPolicy::ExplicitUserOptIn,
            &hooks,
        )
        .unwrap();
        assert!(
            matches!(r.results[0].outcome, MemoryInfectOutcome::Refused(ref m) if m.contains("shifted under lock")),
            "expected shifted-under-lock refusal, got {:?}",
            r.results[0].outcome
        );
        assert_eq!(fs::read_to_string(&target_a).unwrap(), "# Target A\n");
        assert_eq!(fs::read_to_string(&target_b).unwrap(), "# Target B\n");
    }

    #[test]
    fn post_undo_ledger_mutation_failure_propagates_and_never_claims_removed() {
        // Lope HIGH & Triage #5: ledger mutation failure must propagate (non-zero, not Removed).
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        fs::write(env.home.join(".claude/CLAUDE.md"), "# User\n").unwrap();
        let r1 = infect_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        assert_eq!(r1.results[0].outcome, MemoryInfectOutcome::Installed);

        let hooks = OperationHooks {
            fail_post_commit_state: true,
            ..Default::default()
        };
        let r2 =
            uninfect_memory_only_with_hooks(&env, &[MemoryHost::Claude], false, &hooks).unwrap();
        assert!(r2.has_failures());
        assert!(matches!(
            r2.results[0].outcome,
            MemoryUninfectOutcome::Refused(_)
        ));
    }

    #[test]
    fn verify_reports_revoked_block_present_and_not_clean_when_owned_block_remains() {
        // Lope HIGH & Triage #7: revoked host with owned block still on disk -> revoked-block-present, clean=false.
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        fs::write(env.home.join(".claude/CLAUDE.md"), "# User\n").unwrap();
        infect_memory_only(&env, &[MemoryHost::Claude], false).unwrap();

        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.set_revoked("claude", "uninfect-failed-earlier");
            Ok(())
        })
        .unwrap();

        let report = verify_memory_only(&env, &[MemoryHost::Claude]).unwrap();
        assert!(
            !report.clean,
            "revoked host with remaining block must not be clean"
        );
        assert_eq!(report.hosts[0].status, VerifyStatus::RevokedBlockPresent);
        assert!(report.hosts[0].revoked);
    }

    #[test]
    fn preserve_revocation_policy_refuses_revoked_host_even_when_block_unchanged() {
        // Lope MEDIUM: non-explicit paths must never clear revocation even on Unchanged.
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        fs::write(env.home.join(".claude/CLAUDE.md"), "# User\n").unwrap();
        infect_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.set_revoked("claude", "revoked");
            Ok(())
        })
        .unwrap();

        let r = infect_memory_only_with_hooks(
            &env,
            &[MemoryHost::Claude],
            false,
            RevocationPolicy::PreserveRevocation,
            &OperationHooks::default(),
        )
        .unwrap();
        assert!(matches!(
            r.results[0].outcome,
            MemoryInfectOutcome::Refused(_)
        ));
        assert!(load_state_readonly(&env.home, env.xdg_state_home())
            .unwrap()
            .is_revoked("claude"));
    }

    #[test]
    fn unmanaged_legacy_block_reports_not_owned_and_residual_wiring() {
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".gemini")).unwrap();
        let gemini_md = env.home.join(".gemini/GEMINI.md");
        let legacy =
            "<!-- harvey:infect-global START v12 -->\nlegacy\n<!-- harvey:infect-global END -->\n";
        fs::write(&gemini_md, legacy).unwrap();

        let verify = verify_memory_only(&env, &[MemoryHost::Gemini]).unwrap();
        assert_eq!(verify.hosts[0].status, VerifyStatus::NotOwned);
        assert!(verify.hosts[0]
            .residual_wiring
            .contains(&"legacy-bootstrap-present".to_string()));

        let infect = infect_memory_only(&env, &[MemoryHost::Gemini], false).unwrap();
        assert!(matches!(
            infect.results[0].outcome,
            MemoryInfectOutcome::Conflict(_)
        ));
        assert_eq!(fs::read_to_string(&gemini_md).unwrap(), legacy);

        let uninfect = uninfect_memory_only(&env, &[MemoryHost::Gemini], false).unwrap();
        assert_eq!(uninfect.results[0].outcome, MemoryUninfectOutcome::NotOwned);
        assert!(uninfect.results[0].revoked);
        assert!(uninfect.results[0]
            .residual_wiring
            .contains(&"legacy-bootstrap-present".to_string()));
        assert_eq!(fs::read_to_string(&gemini_md).unwrap(), legacy);
    }

    #[test]
    fn parse_hosts_bounds_strictly_to_four_supported_hosts() {
        let ok = parse_hosts(&[
            "codex".into(),
            "claude".into(),
            "gemini".into(),
            "opencode".into(),
            "codex".into(),
        ])
        .unwrap();
        assert_eq!(
            ok,
            vec![
                MemoryHost::Codex,
                MemoryHost::Claude,
                MemoryHost::Gemini,
                MemoryHost::OpenCode,
            ]
        );
        assert!(parse_hosts(&[]).is_err());
        for rejected in [
            "cursor",
            "copilot",
            "vibe",
            "qwen",
            "pi",
            "kimi",
            "opencode2",
            "claude-code",
            "all",
            "",
        ] {
            let err = parse_hosts(&[rejected.into()]).unwrap_err();
            assert!(
                err.to_string().contains("unsupported --host"),
                "expected clear rejection for '{rejected}', got: {err}"
            );
            // Mixed valid + invalid must fail before returning any host.
            assert!(parse_hosts(&["codex".into(), rejected.into()]).is_err());
        }
    }

    #[test]
    fn repair_only_checks_exact_ledger_never_clears_revocation_and_never_creates_files() {
        // Triage #2 (Codex P1-2):
        // 1. Repair refuses when no ledger row exists for (host, real_path, entry)
        //    (e.g. a different CLAUDE_CONFIG_DIR).
        // 2. Repair refuses when target file is missing (never creates files).
        // 3. Repair refuses when host is revoked (never clears revocation).
        // 4. Repair rewrites stripped block ONLY when file exists AND unrevoked
        //    ledger row matches exact (host, real_path, entry).
        let (_tmp, mut env) = make_isolated_env();
        let dir_a = env.home.join("claude-a");
        let dir_b = env.home.join("claude-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(dir_a.join("CLAUDE.md"), "# A\n").unwrap();
        fs::write(dir_b.join("CLAUDE.md"), "# B\n").unwrap();

        env.claude_config_dir = Some(dir_a.clone());
        let inf = infect_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        assert_eq!(inf.results[0].outcome, MemoryInfectOutcome::Installed);

        // Switch CLAUDE_CONFIG_DIR to B (no ledger row for B) -> repair MUST refuse!
        env.claude_config_dir = Some(dir_b.clone());
        let rep_b = repair_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        assert!(matches!(
            rep_b.results[0].outcome,
            MemoryInfectOutcome::Refused(_)
        ));
        assert_eq!(
            fs::read_to_string(dir_b.join("CLAUDE.md")).unwrap(),
            "# B\n"
        );

        // Back to A: delete A/CLAUDE.md -> repair MUST refuse and NEVER recreate file!
        env.claude_config_dir = Some(dir_a.clone());
        fs::remove_file(dir_a.join("CLAUDE.md")).unwrap();
        let rep_missing = repair_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        assert!(matches!(
            rep_missing.results[0].outcome,
            MemoryInfectOutcome::Refused(_)
        ));
        assert!(!dir_a.join("CLAUDE.md").exists());

        // Restore A/CLAUDE.md without block (stripped drift) -> repair rewrites block!
        fs::write(dir_a.join("CLAUDE.md"), "# A\n").unwrap();
        let rep_ok = repair_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        assert_eq!(rep_ok.results[0].outcome, MemoryInfectOutcome::Updated);
        assert!(fs::read_to_string(dir_a.join("CLAUDE.md"))
            .unwrap()
            .contains("<!-- makakoo:infect-memory START v1 -->"));

        // Revoke Claude while leaving a ledger row simulated (race between verify and heal) ->
        // repair MUST refuse and MUST NOT clear revocation!
        mutate_state(&env.home, env.xdg_state_home(), |st| {
            st.set_revoked("claude", "uninfect-memory-only");
            Ok(())
        })
        .unwrap();
        fs::write(dir_a.join("CLAUDE.md"), "# A stripped\n").unwrap();
        let rep_revoked = repair_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        assert!(matches!(
            rep_revoked.results[0].outcome,
            MemoryInfectOutcome::Refused(_)
        ));
        assert_eq!(
            fs::read_to_string(dir_a.join("CLAUDE.md")).unwrap(),
            "# A stripped\n"
        );
        let st = load_state_readonly(&env.home, env.xdg_state_home()).unwrap();
        assert!(st.is_revoked("claude"));
    }

    #[test]
    fn verify_json_emits_stable_schema_cross_platform_for_all_four_hosts() {
        let (_tmp, mut env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".codex")).unwrap();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        fs::create_dir_all(env.home.join(".gemini")).unwrap();
        fs::create_dir_all(env.home.join(".config").join("opencode")).unwrap();

        // Infect supported v1 hosts (Claude, Gemini, OpenCode); Codex is unsupported (D15).
        let inf_codex = infect_memory_only(&env, &[MemoryHost::Codex], false).unwrap();
        assert!(inf_codex.has_failures());
        assert_eq!(
            inf_codex.results[0].outcome,
            MemoryInfectOutcome::Unsupported(CODEX_UNSUPPORTED_REASON.to_string())
        );
        assert!(!env.home.join("AGENTS.md").exists());

        let inf = infect_memory_only(
            &env,
            &[MemoryHost::Claude, MemoryHost::Gemini, MemoryHost::OpenCode],
            false,
        )
        .unwrap();
        assert!(!inf.has_failures());

        let report = verify_memory_only(&env, MemoryHost::ALL).unwrap();
        // Not clean because Codex is unsupported.
        assert!(!report.clean);
        let json: serde_json::Value = serde_json::to_value(&report).unwrap();
        assert_eq!(json["schemaVersion"], 1);
        assert_eq!(json["mode"], "memory-only");
        assert_eq!(json["clean"], false);
        let hosts = json["hosts"].as_array().unwrap();
        assert_eq!(hosts.len(), 4);

        // Exact documented host key set (no internal/legacy keys!).
        let expected_keys: std::collections::BTreeSet<&str> = [
            "entry",
            "format",
            "host",
            "installedMemoryPaths",
            "instructionFile",
            "legacyBlockPresent",
            "memoryPaths",
            "persistsAfterDisconnect",
            "reason",
            "residualWiring",
            "slotPath",
            "status",
            "upToDate",
        ]
        .into_iter()
        .collect();

        let expected_mem = resolved_memory_paths(&env);
        let expected_persist = resolved_persists_after_disconnect(&env);
        assert_eq!(expected_mem.len(), 3);
        assert_eq!(expected_persist.len(), 4);

        for item in hosts {
            let actual_keys: std::collections::BTreeSet<&str> = item
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(actual_keys, expected_keys);
            assert_eq!(
                item["memoryPaths"],
                serde_json::Value::from(expected_mem.clone())
            );
            assert_eq!(
                item["persistsAfterDisconnect"],
                serde_json::Value::from(expected_persist.clone())
            );
        }

        // Codex -> unsupported with codex-global-slot-not-loaded.
        assert_eq!(hosts[0]["host"], "codex");
        assert_eq!(hosts[0]["status"], "unsupported");
        assert_eq!(hosts[0]["reason"], CODEX_UNSUPPORTED_REASON);
        assert_eq!(hosts[0]["upToDate"], false);
        assert_eq!(hosts[0]["legacyBlockPresent"], false);

        // Claude, Gemini, OpenCode -> configured & upToDate.
        for (idx, (id, expected_fmt, expected_entry)) in [
            ("claude", "markdown", "block:makakoo:infect-memory"),
            ("gemini", "markdown", "block:makakoo:infect-memory"),
            ("opencode", "opencode-json", MEMORY_OPENCODE_BLOCK_ID),
        ]
        .iter()
        .enumerate()
        {
            let item = &hosts[idx + 1];
            assert_eq!(item["host"], *id);
            assert_eq!(item["status"], "configured");
            assert_eq!(item["format"], *expected_fmt);
            assert_eq!(item["entry"], *expected_entry);
            assert_eq!(item["upToDate"], true);
            assert_eq!(
                item["installedMemoryPaths"],
                serde_json::Value::from(expected_mem.clone())
            );
        }

        // Moving MAKAKOO_HOME makes verify report upToDate: false + distinct installedMemoryPaths (Triage #7).
        let mh2 = env.makakoo_home.parent().unwrap().join("makakoo-b");
        fs::create_dir_all(&mh2).unwrap();
        env.makakoo_home = mh2;
        let stale = verify_memory_only(&env, &[MemoryHost::Claude, MemoryHost::OpenCode]).unwrap();
        assert!(!stale.clean);
        for h in &stale.hosts {
            assert_eq!(h.status, VerifyStatus::Configured);
            assert!(!h.up_to_date);
            assert_eq!(h.installed_memory_paths.as_ref(), Some(&expected_mem));
            assert_ne!(h.memory_paths, expected_mem);
        }

        // Malformed OpenCode JSON reports `refused` (not `conflict`).
        fs::write(
            env.home
                .join(".config")
                .join("opencode")
                .join("opencode.json"),
            "{ broken json",
        )
        .unwrap();
        let bad = verify_memory_only(&env, &[MemoryHost::OpenCode]).unwrap();
        assert!(!bad.clean);
        assert_eq!(bad.hosts[0].status, VerifyStatus::Refused);
    }
}
