//! Confined, host-scoped, memory-only infect / uninfect / verify engine
//! (Sprint CW-4.1, Spec 21 §4.3–§4.4, CW-0.3 §3).
//!
//! Guarantees:
//! - Touches ONLY the named host's memory pointer slot (no persona, no GYM
//!   hooks, no skill/memory symlinks, no extension hosts, no MCP configs, no
//!   orphan cleanup).
//! - Absent hosts and unnamed hosts are never touched or created.
//! - Durable revocations under `$MAKAKOO_HOME/state/memory-infect.json`
//!   (mode `0600`, atomic write) block future global/watchdog memory repair
//!   until an explicit `infect --memory-only --host <id>` clears them.
//! - Ownership-safe surgical text-span edits with per-resolved-file locking,
//!   hash-only `pendingOp` crash recovery, and byte-exact undo.

pub mod lock;
pub mod safe_fs;
pub mod span;
pub mod state;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use chrono::Utc;
use serde::Serialize;

use crate::infect::pointer::{
    render_memory_only_pointer_body, render_memory_only_pointer_for_opencode,
};
use crate::infect::slots::SlotFormat;

use lock::ResolvedFileLock;
use safe_fs::{
    commit_atomic_rename, next_sibling_tmp_path, read_regular_file_bytes, resolve_safe_target,
    sha256_hex, stage_atomic_temp_file, MemoryHost, PathEnv, SafeTarget,
};
use span::{
    inspect_markdown, inspect_opencode_json, plan_markdown_insert, plan_markdown_replace,
    plan_markdown_undo, plan_opencode_insert, plan_opencode_replace, plan_opencode_undo,
    render_memory_markdown_entry, render_memory_opencode_value, UndoPlan,
};
use state::{
    load_state_readonly, mutate_state, EditKind, LedgerEntry, LedgerEntryState, PendingAction,
    PendingOp, WRITER_VERSION,
};

static OP_COUNTER: AtomicU64 = AtomicU64::new(0);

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
}

impl MemoryInfectReport {
    pub fn has_failures(&self) -> bool {
        self.results.iter().any(|r| {
            matches!(
                r.outcome,
                MemoryInfectOutcome::Conflict(_) | MemoryInfectOutcome::Refused(_)
            )
        })
    }

    pub fn human_summary(&self) -> String {
        let mut out = format!(
            "makakoo infect --memory-only — {} host(s){}\n",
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
        }
        out
    }
}

/// Canonical per-host verification state (Deliver #1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerifyStatus {
    Configured,
    Missing,
    Conflict,
    NotOwned,
}

impl VerifyStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            VerifyStatus::Configured => "configured",
            VerifyStatus::Missing => "missing",
            VerifyStatus::Conflict => "conflict",
            VerifyStatus::NotOwned => "not-owned",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryVerifyHostResult {
    pub host: String,
    pub status: VerifyStatus,
    pub path: String,
    pub resolved_real_path: Option<String>,
    pub block_id: String,
    pub present: bool,
    pub revoked: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryVerifyReport {
    pub schema_version: u32,
    pub mode: &'static str,
    pub clean: bool,
    pub hosts: Vec<MemoryVerifyHostResult>,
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
                "  {:<10} {:<12} {}{}\n",
                h.host, h.status.as_str(), h.path, rev_note
            ));
            if let Some(reason) = &h.reason {
                out.push_str(&format!("    ! {reason}\n"));
            }
        }
        out
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 1. Confined memory-only infect
// ───────────────────────────────────────────────────────────────────────────

pub fn infect_memory_only(
    env: &PathEnv,
    hosts: &[MemoryHost],
    dry_run: bool,
) -> Result<MemoryInfectReport> {
    // Fail closed immediately if existing state file is corrupt / unsupported.
    let _ = load_state_readonly(&env.makakoo_home)?;

    let mut results = Vec::with_capacity(hosts.len());
    for &host in hosts {
        let r = infect_one_host(env, host, dry_run);
        results.push(r);
    }
    Ok(MemoryInfectReport { results, dry_run })
}

fn infect_one_host(env: &PathEnv, host: MemoryHost, dry_run: bool) -> MemoryInfectHostResult {
    let slot_path = host.resolve_slot_path(env);
    if !host.is_present(env) {
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome: MemoryInfectOutcome::Absent,
        };
    }

    let approved_roots = match host.approved_roots(env) {
        Ok(r) => r,
        Err(e) => {
            return MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            }
        }
    };

    let initial_target = match resolve_safe_target(&slot_path, &approved_roots) {
        Ok(t) => t,
        Err(e) => {
            return MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            }
        }
    };

    if dry_run {
        return match dry_run_infect_host(env, host, &initial_target) {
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

    // Acquire per-resolved-file lock before reading/mutating.
    let _file_lock =
        match ResolvedFileLock::acquire_for_path(&env.makakoo_home, initial_target.real_path()) {
            Ok(l) => l,
            Err(e) => {
                return MemoryInfectHostResult {
                    host,
                    path: slot_path,
                    outcome: MemoryInfectOutcome::Refused(e.to_string()),
                }
            }
        };

    // Re-resolve inside the lock (CW-0.3 §3 recheck-before-replace).
    let target = match resolve_safe_target(&slot_path, &approved_roots) {
        Ok(t) => t,
        Err(e) => {
            return MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            }
        }
    };
    let real_path = target.real_path().to_path_buf();
    let real_path_str = real_path.to_string_lossy().to_string();

    // Crash recovery for any interrupted previous op on this file.
    if let Err(e) = reconcile_pending_op(&env.makakoo_home, host, &real_path_str) {
        return MemoryInfectHostResult {
            host,
            path: slot_path,
            outcome: MemoryInfectOutcome::Conflict(e.to_string()),
        };
    }

    let state = match load_state_readonly(&env.makakoo_home) {
        Ok(s) => s,
        Err(e) => {
            return MemoryInfectHostResult {
                host,
                path: slot_path,
                outcome: MemoryInfectOutcome::Refused(e.to_string()),
            }
        }
    };
    let existing_ledger = state
        .find_entry(host.as_str(), &real_path_str, host.block_id())
        .cloned();

    let (orig_text, file_mode, created_file) = match &target {
        SafeTarget::Existing { real_path, mode } => match read_utf8_regular(real_path) {
            Ok(s) => (Some(s), *mode, false),
            Err(e) => {
                return MemoryInfectHostResult {
                    host,
                    path: slot_path,
                    outcome: MemoryInfectOutcome::Refused(e.to_string()),
                }
            }
        },
        SafeTarget::Missing { .. } => (None, host.default_new_file_mode(), true),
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
) -> Result<MemoryInfectOutcome> {
    let state = load_state_readonly(&env.makakoo_home)?;
    let real_path_str = target.real_path().to_string_lossy().to_string();
    let existing_ledger = state.find_entry(host.as_str(), &real_path_str, host.block_id());

    let orig_text = match target {
        SafeTarget::Existing { real_path, .. } => Some(read_utf8_regular(real_path)?),
        SafeTarget::Missing { .. } => None,
    };

    match host.format() {
        SlotFormat::Markdown => {
            let desired =
                render_memory_markdown_entry(&render_memory_only_pointer_body(&env.makakoo_home));
            if let Some(raw) = orig_text.as_deref() {
                let insp = inspect_markdown(raw)?;
                if insp.legacy_span.is_some() && existing_ledger.is_none() {
                    return Ok(MemoryInfectOutcome::Conflict(
                        "unmanaged legacy infect block present".into(),
                    ));
                }
                if let Some((s, e)) = insp.memory_span {
                    let found = &raw[s..e];
                    match existing_ledger {
                        Some(le) if sha256_hex(found.as_bytes()) == le.entry_sha256 => {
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
            Ok(MemoryInfectOutcome::DryRun)
        }
        SlotFormat::OpencodeJson => {
            let desired_val = render_memory_opencode_value(
                &render_memory_only_pointer_for_opencode(&env.makakoo_home),
            );
            let desired_json = serde_json::to_string(&desired_val)?;
            if let Some(raw) = orig_text.as_deref() {
                let insp = inspect_opencode_json(raw)?;
                if insp.legacy_elem_idx.is_some() && existing_ledger.is_none() {
                    return Ok(MemoryInfectOutcome::Conflict(
                        "unmanaged legacy OpenCode infect entry present".into(),
                    ));
                }
                if let (Some(arr), Some(idx)) = (&insp.instructions_array, insp.memory_elem_idx) {
                    let elem = &arr.elements[idx];
                    let found = &raw[elem.start..elem.end];
                    match existing_ledger {
                        Some(le) if sha256_hex(found.as_bytes()) == le.entry_sha256 => {
                            if found == desired_json {
                                return Ok(MemoryInfectOutcome::Unchanged);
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

#[allow(clippy::too_many_arguments)]
fn apply_markdown_infect(
    env: &PathEnv,
    host: MemoryHost,
    real_path: &std::path::Path,
    real_path_str: &str,
    orig_text: Option<&str>,
    file_mode: u32,
    created_file: bool,
    existing_ledger: Option<&LedgerEntry>,
) -> MemoryInfectOutcome {
    let desired_entry =
        render_memory_markdown_entry(&render_memory_only_pointer_body(&env.makakoo_home));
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
                    if found == desired_entry {
                        // Already up to date; explicit infect still clears revocation.
                        if let Err(err) = mutate_state(&env.makakoo_home, |st| {
                            st.clear_revoked(host.as_str());
                            Ok(())
                        }) {
                            return MemoryInfectOutcome::Refused(err.to_string());
                        }
                        return MemoryInfectOutcome::Unchanged;
                    }
                    // Surgical in-place update of our unchanged owned block.
                    let post_text = plan_markdown_replace(raw, (s, e), &desired_entry);
                    let mut updated_entry = le.clone();
                    updated_entry.post_write_file_sha256 = sha256_hex(post_text.as_bytes());
                    updated_entry.entry_bytes = desired_entry;
                    updated_entry.entry_sha256 = desired_sha;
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
                    );
                }
                Some(_) => {
                    let _ = mutate_state(&env.makakoo_home, |st| {
                        st.mark_entry_conflict(host.as_str(), real_path_str, host.block_id());
                        Ok(())
                    });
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

    // Fresh insertion (no existing memory block).
    let base = orig_text.unwrap_or("");
    let pre_sha = orig_text.map(|s| sha256_hex(s.as_bytes()));
    let plan = plan_markdown_insert(base, &desired_entry);
    let post_sha = sha256_hex(plan.post_text.as_bytes());
    let new_entry = LedgerEntry {
        host: host.as_str().to_string(),
        resolved_real_path: real_path_str.to_string(),
        block_id: host.block_id().to_string(),
        created_file,
        pre_write_file_sha256: pre_sha.clone(),
        post_write_file_sha256: post_sha,
        entry_bytes: plan.entry_bytes,
        entry_sha256: desired_sha,
        separator_before_bytes: plan.separator_before_bytes,
        separator_after_bytes: plan.separator_after_bytes,
        edit_kind: EditKind::MarkdownBlock,
        created_instructions_key: false,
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
        PendingAction::Install,
        new_entry,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_opencode_infect(
    env: &PathEnv,
    host: MemoryHost,
    real_path: &std::path::Path,
    real_path_str: &str,
    orig_text: Option<&str>,
    file_mode: u32,
    created_file: bool,
    existing_ledger: Option<&LedgerEntry>,
) -> MemoryInfectOutcome {
    let desired_val =
        render_memory_opencode_value(&render_memory_only_pointer_for_opencode(&env.makakoo_home));
    let desired_json = match serde_json::to_string(&desired_val) {
        Ok(s) => s,
        Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
    };
    let desired_sha = sha256_hex(desired_json.as_bytes());

    if let Some(raw) = orig_text {
        let insp = match inspect_opencode_json(raw) {
            Ok(i) => i,
            Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
        };

        if insp.legacy_elem_idx.is_some() && existing_ledger.is_none() {
            return MemoryInfectOutcome::Conflict(format!(
                "unmanaged legacy OpenCode entry present in {}; refusing overwrite",
                real_path.display()
            ));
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
                    if found == desired_json {
                        if let Err(err) = mutate_state(&env.makakoo_home, |st| {
                            st.clear_revoked(host.as_str());
                            Ok(())
                        }) {
                            return MemoryInfectOutcome::Refused(err.to_string());
                        }
                        return MemoryInfectOutcome::Unchanged;
                    }
                    let (post_text, new_entry_json) =
                        match plan_opencode_replace(raw, (elem.start, elem.end), &desired_val) {
                            Ok(res) => res,
                            Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
                        };
                    let mut updated_entry = le.clone();
                    updated_entry.post_write_file_sha256 = sha256_hex(post_text.as_bytes());
                    updated_entry.entry_bytes = new_entry_json;
                    updated_entry.entry_sha256 = desired_sha;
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
                    );
                }
                Some(_) => {
                    let _ = mutate_state(&env.makakoo_home, |st| {
                        st.mark_entry_conflict(host.as_str(), real_path_str, host.block_id());
                        Ok(())
                    });
                    return MemoryInfectOutcome::Conflict(format!(
                        "owned OpenCode entry {} in {} was modified by user",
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

    let pre_sha = orig_text.map(|s| sha256_hex(s.as_bytes()));
    let plan = match plan_opencode_insert(orig_text, &desired_val) {
        Ok(p) => p,
        Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
    };
    let post_sha = sha256_hex(plan.post_text.as_bytes());
    let new_entry = LedgerEntry {
        host: host.as_str().to_string(),
        resolved_real_path: real_path_str.to_string(),
        block_id: host.block_id().to_string(),
        created_file,
        pre_write_file_sha256: pre_sha.clone(),
        post_write_file_sha256: post_sha,
        entry_bytes: plan.entry_bytes,
        entry_sha256: desired_sha,
        separator_before_bytes: plan.separator_before_bytes,
        separator_after_bytes: plan.separator_after_bytes,
        edit_kind: EditKind::OpencodeJson,
        created_instructions_key: plan.created_instructions_key,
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
        PendingAction::Install,
        new_entry,
    )
}

#[allow(clippy::too_many_arguments)]
fn commit_file_write(
    env: &PathEnv,
    host: MemoryHost,
    real_path: &std::path::Path,
    real_path_str: &str,
    pre_sha: Option<String>,
    post_text: &str,
    file_mode: u32,
    action: PendingAction,
    mut ledger_entry: LedgerEntry,
) -> MemoryInfectOutcome {
    let tmp_path = match next_sibling_tmp_path(real_path, "mem") {
        Ok(p) => p,
        Err(e) => return MemoryInfectOutcome::Refused(e.to_string()),
    };
    if let Err(e) = stage_atomic_temp_file(&tmp_path, post_text.as_bytes(), file_mode) {
        return MemoryInfectOutcome::Refused(e.to_string());
    }

    // Re-canonicalize anticipated path won't change after rename on existing file;
    // include the non-secret ledger entry on pendingOp so post-rename crash
    // recovery can commit ownership cleanly.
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
        tmp_path: tmp_path.to_string_lossy().to_string(),
        started_at: Utc::now().to_rfc3339(),
        pending_entry: Some(ledger_entry.clone()),
    };
    if let Err(e) = mutate_state(&env.makakoo_home, |st| {
        st.set_pending_op(pending);
        Ok(())
    }) {
        let _ = fs::remove_file(&tmp_path);
        return MemoryInfectOutcome::Refused(e.to_string());
    }

    if let Err(e) = commit_atomic_rename(&tmp_path, real_path) {
        let _ = mutate_state(&env.makakoo_home, |st| {
            st.clear_pending_op(&op_id);
            Ok(())
        });
        return MemoryInfectOutcome::Refused(e.to_string());
    }

    // Re-canonicalize after creating a new file so ledger stores the exact realpath.
    if let Ok(canon) = fs::canonicalize(real_path) {
        ledger_entry.resolved_real_path = canon.to_string_lossy().to_string();
    }

    if let Err(e) = mutate_state(&env.makakoo_home, |st| {
        st.clear_pending_op(&op_id);
        st.clear_revoked(host.as_str());
        st.upsert_entry(ledger_entry);
        Ok(())
    }) {
        return MemoryInfectOutcome::Refused(e.to_string());
    }

    match action {
        PendingAction::Install => MemoryInfectOutcome::Installed,
        PendingAction::Update => MemoryInfectOutcome::Updated,
        PendingAction::Undo => MemoryInfectOutcome::Updated,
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
    let _ = load_state_readonly(&env.makakoo_home)?;

    let mut results = Vec::with_capacity(hosts.len());
    for &host in hosts {
        results.push(uninfect_one_host(env, host, dry_run));
    }
    Ok(MemoryUninfectReport { results, dry_run })
}

fn uninfect_one_host(
    env: &PathEnv,
    host: MemoryHost,
    dry_run: bool,
) -> MemoryUninfectHostResult {
    let slot_path = host.resolve_slot_path(env);

    // Step 1 (CW-0.3 §3): persist revocation BEFORE attempting undo so future
    // global/watchdog repair remains blocked even if undo hits a conflict.
    if !dry_run {
        if let Err(e) = mutate_state(&env.makakoo_home, |st| {
            st.set_revoked(host.as_str(), "uninfect-memory-only");
            Ok(())
        }) {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: false,
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            };
        }
    }

    let state = match load_state_readonly(&env.makakoo_home) {
        Ok(s) => s,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: !dry_run,
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };

    let approved_roots = match host.approved_roots(env) {
        Ok(r) => r,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: !dry_run,
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };

    let initial_target = match resolve_safe_target(&slot_path, &approved_roots) {
        Ok(t) => t,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: !dry_run,
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };
    let initial_real_str = initial_target.real_path().to_string_lossy().to_string();

    let ledger_entry = state
        .find_entry(host.as_str(), &initial_real_str, host.block_id())
        .cloned();
    let Some(entry) = ledger_entry else {
        // No ledger ownership row: inspect safely (never touch unmanaged files!).
        if let SafeTarget::Existing { real_path, .. } = &initial_target {
            match read_utf8_regular(real_path) {
                Ok(raw) => {
                    let has_unmanaged = match host.format() {
                        SlotFormat::Markdown => match inspect_markdown(&raw) {
                            Ok(i) => i.memory_span.is_some() || i.legacy_span.is_some(),
                            Err(e) => {
                                return MemoryUninfectHostResult {
                                    host,
                                    path: slot_path,
                                    revoked: !dry_run,
                                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                                }
                            }
                        },
                        SlotFormat::OpencodeJson => match inspect_opencode_json(&raw) {
                            Ok(i) => i.memory_elem_idx.is_some() || i.legacy_elem_idx.is_some(),
                            Err(e) => {
                                return MemoryUninfectHostResult {
                                    host,
                                    path: slot_path,
                                    revoked: !dry_run,
                                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                                }
                            }
                        },
                        SlotFormat::KimiYaml => false,
                    };
                    if has_unmanaged {
                        return MemoryUninfectHostResult {
                            host,
                            path: slot_path,
                            revoked: !dry_run,
                            outcome: MemoryUninfectOutcome::NotOwned,
                        };
                    }
                }
                Err(e) => {
                    return MemoryUninfectHostResult {
                        host,
                        path: slot_path,
                        revoked: !dry_run,
                        outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                    }
                }
            }
        }
        return MemoryUninfectHostResult {
            host,
            path: slot_path,
            revoked: !dry_run,
            outcome: MemoryUninfectOutcome::AlreadyAbsent,
        };
    };

    let target_to_check = slot_path.clone();

    if dry_run {
        let outcome = match &initial_target {
            SafeTarget::Missing { .. } => MemoryUninfectOutcome::AlreadyAbsent,
            SafeTarget::Existing { real_path, .. } => match read_utf8_regular(real_path) {
                Ok(raw) => match compute_undo_plan(host, &raw, &entry) {
                    Ok(UndoPlan::Unlink | UndoPlan::Write(_)) => MemoryUninfectOutcome::DryRun,
                    Ok(UndoPlan::AlreadyAbsent) => MemoryUninfectOutcome::AlreadyAbsent,
                    Ok(UndoPlan::Conflict(msg)) => MemoryUninfectOutcome::Conflict(msg),
                    Err(e) => MemoryUninfectOutcome::Refused(e.to_string()),
                },
                Err(e) => MemoryUninfectOutcome::Refused(e.to_string()),
            },
        };
        return MemoryUninfectHostResult {
            host,
            path: slot_path,
            revoked: false,
            outcome,
        };
    }

    let _file_lock =
        match ResolvedFileLock::acquire_for_path(&env.makakoo_home, initial_target.real_path()) {
            Ok(l) => l,
            Err(e) => {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                }
            }
        };

    // Re-validate inside the lock.
    let target = match resolve_safe_target(&target_to_check, &approved_roots) {
        Ok(t) => t,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };

    if let Err(e) = reconcile_pending_op(&env.makakoo_home, host, &entry.resolved_real_path) {
        return MemoryUninfectHostResult {
            host,
            path: slot_path,
            revoked: true,
            outcome: MemoryUninfectOutcome::Conflict(e.to_string()),
        };
    }

    let (real_path, file_mode) = match target {
        SafeTarget::Missing { .. } => {
            let _ = mutate_state(&env.makakoo_home, |st| {
                st.remove_entry(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            });
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                outcome: MemoryUninfectOutcome::AlreadyAbsent,
            };
        }
        SafeTarget::Existing { real_path, mode } => (real_path, mode),
    };

    let current_text = match read_utf8_regular(&real_path) {
        Ok(s) => s,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };

    let undo_plan = match compute_undo_plan(host, &current_text, &entry) {
        Ok(p) => p,
        Err(e) => {
            return MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                outcome: MemoryUninfectOutcome::Refused(e.to_string()),
            }
        }
    };

    match undo_plan {
        UndoPlan::AlreadyAbsent => {
            let _ = mutate_state(&env.makakoo_home, |st| {
                st.remove_entry(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            });
            MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                outcome: MemoryUninfectOutcome::AlreadyAbsent,
            }
        }
        UndoPlan::Conflict(reason) => {
            let _ = mutate_state(&env.makakoo_home, |st| {
                st.mark_entry_conflict(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            });
            MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                outcome: MemoryUninfectOutcome::Conflict(format!(
                    "{} ({}: {})",
                    reason,
                    real_path.display(),
                    entry.block_id
                )),
            }
        }
        UndoPlan::Unlink => {
            if let Err(e) = fs::remove_file(&real_path) {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    outcome: MemoryUninfectOutcome::Refused(format!(
                        "failed to unlink {}: {e}",
                        real_path.display()
                    )),
                };
            }
            let _ = mutate_state(&env.makakoo_home, |st| {
                st.remove_entry(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            });
            MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                outcome: MemoryUninfectOutcome::Removed,
            }
        }
        UndoPlan::Write(restored) => {
            let tmp_path = match next_sibling_tmp_path(&real_path, "undo") {
                Ok(p) => p,
                Err(e) => {
                    return MemoryUninfectHostResult {
                        host,
                        path: slot_path,
                        revoked: true,
                        outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                    }
                }
            };
            if let Err(e) = stage_atomic_temp_file(&tmp_path, restored.as_bytes(), file_mode) {
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }
            let op_id = next_op_id();
            let pending = PendingOp {
                op_id: op_id.clone(),
                host: host.as_str().to_string(),
                resolved_real_path: entry.resolved_real_path.clone(),
                block_id: entry.block_id.clone(),
                action: PendingAction::Undo,
                pre_write_file_sha256: Some(sha256_hex(current_text.as_bytes())),
                target_post_write_file_sha256: Some(sha256_hex(restored.as_bytes())),
                entry_sha256: entry.entry_sha256.clone(),
                tmp_path: tmp_path.to_string_lossy().to_string(),
                started_at: Utc::now().to_rfc3339(),
                pending_entry: None,
            };
            if let Err(e) = mutate_state(&env.makakoo_home, |st| {
                st.set_pending_op(pending);
                Ok(())
            }) {
                let _ = fs::remove_file(&tmp_path);
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }
            if let Err(e) = commit_atomic_rename(&tmp_path, &real_path) {
                let _ = mutate_state(&env.makakoo_home, |st| {
                    st.clear_pending_op(&op_id);
                    Ok(())
                });
                return MemoryUninfectHostResult {
                    host,
                    path: slot_path,
                    revoked: true,
                    outcome: MemoryUninfectOutcome::Refused(e.to_string()),
                };
            }
            let _ = mutate_state(&env.makakoo_home, |st| {
                st.clear_pending_op(&op_id);
                st.remove_entry(host.as_str(), &entry.resolved_real_path, &entry.block_id);
                Ok(())
            });
            MemoryUninfectHostResult {
                host,
                path: slot_path,
                revoked: true,
                outcome: MemoryUninfectOutcome::Removed,
            }
        }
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
// 3. Read-only memory-only verify
// ───────────────────────────────────────────────────────────────────────────

/// Strictly read-only verification per host. Never creates directories, lock
/// files, state files, or target modifications.
pub fn verify_memory_only(env: &PathEnv, hosts: &[MemoryHost]) -> Result<MemoryVerifyReport> {
    let state = load_state_readonly(&env.makakoo_home)?;
    let mut results = Vec::with_capacity(hosts.len());
    for &host in hosts {
        results.push(verify_one_host(env, host, &state));
    }
    let clean = results.iter().all(|h| h.status == VerifyStatus::Configured);
    Ok(MemoryVerifyReport {
        schema_version: state::STATE_SCHEMA_VERSION,
        mode: "memory-only",
        clean,
        hosts: results,
    })
}

fn verify_one_host(
    env: &PathEnv,
    host: MemoryHost,
    state: &state::MemoryInfectState,
) -> MemoryVerifyHostResult {
    let slot_path = host.resolve_slot_path(env);
    let path_str = slot_path.to_string_lossy().to_string();
    let present = host.is_present(env);
    let revoked = state.is_revoked(host.as_str());
    let block_id = host.block_id().to_string();

    let approved_roots = match host.approved_roots(env) {
        Ok(r) => r,
        Err(e) => {
            return MemoryVerifyHostResult {
                host: host.as_str().to_string(),
                status: VerifyStatus::Conflict,
                path: path_str,
                resolved_real_path: None,
                block_id,
                present,
                revoked,
                reason: Some(e.to_string()),
            }
        }
    };

    let target = match resolve_safe_target(&slot_path, &approved_roots) {
        Ok(t) => t,
        Err(e) => {
            return MemoryVerifyHostResult {
                host: host.as_str().to_string(),
                status: VerifyStatus::Conflict,
                path: path_str,
                resolved_real_path: None,
                block_id,
                present,
                revoked,
                reason: Some(e.to_string()),
            }
        }
    };

    let real_path_str = target.real_path().to_string_lossy().to_string();
    let ledger = state.find_entry(host.as_str(), &real_path_str, host.block_id());

    // Check pending crash op without modifying disk.
    if let Some(pending) = state.pending_op_for(host.as_str(), &real_path_str) {
        let cur_sha = match &target {
            SafeTarget::Existing { real_path, .. } => read_regular_file_bytes(real_path)
                .ok()
                .map(|b| sha256_hex(&b)),
            SafeTarget::Missing { .. } => None,
        };
        if cur_sha != pending.pre_write_file_sha256
            && cur_sha != pending.target_post_write_file_sha256
        {
            return MemoryVerifyHostResult {
                host: host.as_str().to_string(),
                status: VerifyStatus::Conflict,
                path: path_str,
                resolved_real_path: Some(real_path_str),
                block_id,
                present,
                revoked,
                reason: Some("interrupted write diverged on disk".into()),
            };
        }
    }

    let raw = match &target {
        SafeTarget::Missing { .. } => {
            return MemoryVerifyHostResult {
                host: host.as_str().to_string(),
                status: VerifyStatus::Missing,
                path: path_str,
                resolved_real_path: Some(real_path_str),
                block_id,
                present,
                revoked,
                reason: if revoked {
                    Some("host memory is revoked".into())
                } else if !present {
                    Some("host is absent".into())
                } else {
                    Some("slot file does not exist".into())
                },
            };
        }
        SafeTarget::Existing { real_path, .. } => match read_utf8_regular(real_path) {
            Ok(s) => s,
            Err(e) => {
                return MemoryVerifyHostResult {
                    host: host.as_str().to_string(),
                    status: VerifyStatus::Conflict,
                    path: path_str,
                    resolved_real_path: Some(real_path_str),
                    block_id,
                    present,
                    revoked,
                    reason: Some(e.to_string()),
                }
            }
        },
    };

    let (found_memory_slice, has_legacy) = match host.format() {
        SlotFormat::Markdown => match inspect_markdown(&raw) {
            Ok(i) => (i.memory_span.map(|(s, e)| &raw[s..e]), i.legacy_span.is_some()),
            Err(e) => {
                return MemoryVerifyHostResult {
                    host: host.as_str().to_string(),
                    status: VerifyStatus::Conflict,
                    path: path_str,
                    resolved_real_path: Some(real_path_str),
                    block_id,
                    present,
                    revoked,
                    reason: Some(e.to_string()),
                }
            }
        },
        SlotFormat::OpencodeJson => match inspect_opencode_json(&raw) {
            Ok(i) => {
                let slice = i
                    .instructions_array
                    .as_ref()
                    .and_then(|arr| i.memory_elem_idx.map(|idx| &arr.elements[idx]))
                    .map(|el| &raw[el.start..el.end]);
                (slice, i.legacy_elem_idx.is_some())
            }
            Err(e) => {
                return MemoryVerifyHostResult {
                    host: host.as_str().to_string(),
                    status: VerifyStatus::Conflict,
                    path: path_str,
                    resolved_real_path: Some(real_path_str),
                    block_id,
                    present,
                    revoked,
                    reason: Some(e.to_string()),
                }
            }
        },
        SlotFormat::KimiYaml => (None, false),
    };

    if let Some(le) = ledger {
        if le.state == LedgerEntryState::Conflict {
            return MemoryVerifyHostResult {
                host: host.as_str().to_string(),
                status: VerifyStatus::Conflict,
                path: path_str,
                resolved_real_path: Some(real_path_str),
                block_id,
                present,
                revoked,
                reason: Some("ledger entry is marked conflict".into()),
            };
        }
        match found_memory_slice {
            Some(slice) if sha256_hex(slice.as_bytes()) == le.entry_sha256 => {
                MemoryVerifyHostResult {
                    host: host.as_str().to_string(),
                    status: VerifyStatus::Configured,
                    path: path_str,
                    resolved_real_path: Some(real_path_str),
                    block_id,
                    present,
                    revoked,
                    reason: None,
                }
            }
            Some(_) => MemoryVerifyHostResult {
                host: host.as_str().to_string(),
                status: VerifyStatus::Conflict,
                path: path_str,
                resolved_real_path: Some(real_path_str),
                block_id,
                present,
                revoked,
                reason: Some("owned memory block was modified by user".into()),
            },
            None => MemoryVerifyHostResult {
                host: host.as_str().to_string(),
                status: VerifyStatus::Missing,
                path: path_str,
                resolved_real_path: Some(real_path_str),
                block_id,
                present,
                revoked,
                reason: Some("owned memory block is absent from file".into()),
            },
        }
    } else if found_memory_slice.is_some() || has_legacy {
        MemoryVerifyHostResult {
            host: host.as_str().to_string(),
            status: VerifyStatus::NotOwned,
            path: path_str,
            resolved_real_path: Some(real_path_str),
            block_id,
            present,
            revoked,
            reason: Some("memory/bootstrap block exists without ownership ledger entry".into()),
        }
    } else {
        MemoryVerifyHostResult {
            host: host.as_str().to_string(),
            status: VerifyStatus::Missing,
            path: path_str,
            resolved_real_path: Some(real_path_str),
            block_id,
            present,
            revoked,
            reason: if revoked {
                Some("host memory is revoked".into())
            } else {
                None
            },
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Helpers
// ───────────────────────────────────────────────────────────────────────────

fn read_utf8_regular(real_path: &std::path::Path) -> Result<String> {
    let bytes = read_regular_file_bytes(real_path)?;
    String::from_utf8(bytes)
        .map_err(|e| anyhow::anyhow!("non-UTF-8 file {}: {e}", real_path.display()))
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
/// `(host, resolved_real_path)` (CW-0.3 §3 crash recovery).
fn reconcile_pending_op(
    makakoo_home: &std::path::Path,
    host: MemoryHost,
    resolved_real_path: &str,
) -> Result<()> {
    let state = load_state_readonly(makakoo_home)?;
    let Some(op) = state.pending_op_for(host.as_str(), resolved_real_path).cloned() else {
        return Ok(());
    };

    // Unlink any leftover temp file from the interrupted write.
    let _ = fs::remove_file(&op.tmp_path);

    let real_path = PathBuf::from(resolved_real_path);
    let current_sha = if real_path.exists() {
        Some(sha256_hex(&read_regular_file_bytes(&real_path)?))
    } else {
        None
    };

    if current_sha == op.target_post_write_file_sha256 {
        // Rename completed before crash -> finish committing state.
        mutate_state(makakoo_home, |st| {
            st.clear_pending_op(&op.op_id);
            match op.action {
                PendingAction::Undo => {
                    st.remove_entry(&op.host, &op.resolved_real_path, &op.block_id);
                }
                PendingAction::Install | PendingAction::Update => {
                    st.clear_revoked(&op.host);
                    if let Some(entry) = op.pending_entry.clone() {
                        st.upsert_entry(entry);
                    }
                }
            }
            Ok(())
        })?;
        Ok(())
    } else if current_sha == op.pre_write_file_sha256 {
        // Crash occurred before rename -> clear pendingOp cleanly.
        mutate_state(makakoo_home, |st| {
            st.clear_pending_op(&op.op_id);
            Ok(())
        })?;
        Ok(())
    } else {
        // External modification happened -> mark conflict and refuse.
        mutate_state(makakoo_home, |st| {
            st.clear_pending_op(&op.op_id);
            st.mark_entry_conflict(&op.host, &op.resolved_real_path, &op.block_id);
            Ok(())
        })?;
        bail!(
            "crash recovery detected external modification on {} ({})",
            resolved_real_path,
            op.block_id
        );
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
    fn crash_recovery_reconciles_post_rename_pre_rename_and_diverged() {
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        let claude_md = env.home.join(".claude/CLAUDE.md");
        fs::write(&claude_md, "# Original\n").unwrap();

        // Install once so we have a valid ledger entry shape.
        let r1 = infect_memory_only(&env, &[MemoryHost::Claude], false).unwrap();
        assert_eq!(r1.results[0].outcome, MemoryInfectOutcome::Installed);
        let real_path = fs::canonicalize(&claude_md).unwrap();
        let real_str = real_path.to_string_lossy().to_string();
        let saved_entry = load_state_readonly(&env.makakoo_home)
            .unwrap()
            .find_entry("claude", &real_str, MemoryHost::Claude.block_id())
            .unwrap()
            .clone();

        // 1. Post-rename crash: file already has post_write_file_sha256, ledger lacks entry, tmp leftover exists.
        let leftover_tmp = real_path.with_extension("leftover.tmp");
        fs::write(&leftover_tmp, b"tmp").unwrap();
        mutate_state(&env.makakoo_home, |st| {
            st.entries.clear();
            st.set_revoked("claude", "prior");
            st.set_pending_op(PendingOp {
                op_id: "op-post".into(),
                host: "claude".into(),
                resolved_real_path: real_str.clone(),
                block_id: MemoryHost::Claude.block_id().into(),
                action: PendingAction::Install,
                pre_write_file_sha256: saved_entry.pre_write_file_sha256.clone(),
                target_post_write_file_sha256: Some(saved_entry.post_write_file_sha256.clone()),
                entry_sha256: saved_entry.entry_sha256.clone(),
                tmp_path: leftover_tmp.to_string_lossy().to_string(),
                started_at: Utc::now().to_rfc3339(),
                pending_entry: Some(saved_entry.clone()),
            });
            Ok(())
        })
        .unwrap();

        reconcile_pending_op(&env.makakoo_home, MemoryHost::Claude, &real_str).unwrap();
        assert!(!leftover_tmp.exists());
        let st_after_post = load_state_readonly(&env.makakoo_home).unwrap();
        assert!(st_after_post.pending_ops.is_empty());
        assert!(!st_after_post.is_revoked("claude"));
        assert!(st_after_post
            .find_entry("claude", &real_str, MemoryHost::Claude.block_id())
            .is_some());

        // 2. Pre-rename crash: disk matches pre_write_file_sha256.
        let cur_sha = sha256_hex(&fs::read(&real_path).unwrap());
        mutate_state(&env.makakoo_home, |st| {
            st.set_pending_op(PendingOp {
                op_id: "op-pre".into(),
                host: "claude".into(),
                resolved_real_path: real_str.clone(),
                block_id: MemoryHost::Claude.block_id().into(),
                action: PendingAction::Update,
                pre_write_file_sha256: Some(cur_sha.clone()),
                target_post_write_file_sha256: Some("0000".into()),
                entry_sha256: saved_entry.entry_sha256.clone(),
                tmp_path: leftover_tmp.to_string_lossy().to_string(),
                started_at: Utc::now().to_rfc3339(),
                pending_entry: None,
            });
            Ok(())
        })
        .unwrap();
        reconcile_pending_op(&env.makakoo_home, MemoryHost::Claude, &real_str).unwrap();
        assert!(load_state_readonly(&env.makakoo_home)
            .unwrap()
            .pending_ops
            .is_empty());

        // 3. Diverged external modification: matches neither pre nor post -> conflict.
        mutate_state(&env.makakoo_home, |st| {
            st.set_pending_op(PendingOp {
                op_id: "op-div".into(),
                host: "claude".into(),
                resolved_real_path: real_str.clone(),
                block_id: MemoryHost::Claude.block_id().into(),
                action: PendingAction::Update,
                pre_write_file_sha256: Some("1111".into()),
                target_post_write_file_sha256: Some("2222".into()),
                entry_sha256: saved_entry.entry_sha256.clone(),
                tmp_path: leftover_tmp.to_string_lossy().to_string(),
                started_at: Utc::now().to_rfc3339(),
                pending_entry: None,
            });
            Ok(())
        })
        .unwrap();
        assert!(reconcile_pending_op(&env.makakoo_home, MemoryHost::Claude, &real_str).is_err());
        let st_div = load_state_readonly(&env.makakoo_home).unwrap();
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
    fn unmanaged_legacy_block_reports_not_owned_and_refuses_overwrite() {
        let (_tmp, env) = make_isolated_env();
        fs::create_dir_all(env.home.join(".gemini")).unwrap();
        let gemini_md = env.home.join(".gemini/GEMINI.md");
        let legacy = "<!-- harvey:infect-global START v12 -->\nlegacy\n<!-- harvey:infect-global END -->\n";
        fs::write(&gemini_md, legacy).unwrap();

        let verify = verify_memory_only(&env, &[MemoryHost::Gemini]).unwrap();
        assert_eq!(verify.hosts[0].status, VerifyStatus::NotOwned);

        let infect = infect_memory_only(&env, &[MemoryHost::Gemini], false).unwrap();
        assert!(matches!(
            infect.results[0].outcome,
            MemoryInfectOutcome::Conflict(_)
        ));
        assert_eq!(fs::read_to_string(&gemini_md).unwrap(), legacy);

        let uninfect = uninfect_memory_only(&env, &[MemoryHost::Gemini], false).unwrap();
        assert_eq!(uninfect.results[0].outcome, MemoryUninfectOutcome::NotOwned);
        assert!(uninfect.results[0].revoked);
        assert_eq!(fs::read_to_string(&gemini_md).unwrap(), legacy);
    }
}
