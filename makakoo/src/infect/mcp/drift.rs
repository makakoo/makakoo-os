//! Drift detection + repair across the broader infect surface.
//!
//! Catches the bug class that bit Sebastian 2026-04-18 and any
//! similar variant: bootstrap missing, MCP entry missing/stale, dead
//! `~/HARVEY/skills-shared` symlink, recursive symlink inside the
//! shared auto-memory dir.
//!
//! Detection is read-only and side-effect-free. Repair is idempotent
//! and only touches the specific drift items the audit found —
//! nothing else.

#![allow(dead_code)]

use std::fs;
use std::path::Path;

use anyhow::Result;

use crate::infect::mcp::{McpServerSpec, McpTarget};
use crate::infect::memory::safe_fs::{read_regular_file_bytes, sha256_hex, MemoryHost, PathEnv};
use crate::infect::memory::span::{inspect_markdown, inspect_opencode_json};
use crate::infect::memory::{verify_one_host, VerifyStatus};
use crate::infect::pointer::{render_pointer_body, render_pointer_for_opencode};
use crate::infect::writer::{render_markdown_block, render_opencode_entry};

/// Per-target drift status. Every field defaults to `false` (clean).
#[derive(Debug, Default, Clone)]
pub struct DriftReport {
    pub target: Option<McpTarget>,
    pub mcp_missing: bool,
    pub mcp_stale_path: bool,
    pub mcp_stale_env: bool,
    pub bootstrap_missing: bool,
    /// Present global `harvey:infect-global` block whose content drifted from
    /// the current canonical pointer (distinct from `bootstrap_missing`, which
    /// means no global-infect block exists on disk).
    pub bootstrap_stale: bool,
    pub memory_broken: bool,
    pub memory_wrong_target: bool,
    pub skills_broken: bool,
    pub skills_wrong_target: bool,
    pub recursive_symlink_in_memory: bool,
    /// Sprint-010: GYM error-funnel hook missing from a CLI that
    /// supports the JS Stop-hook convention (claude, gemini, opencode).
    pub gym_hook_missing: bool,
    /// Sprint-010: GYM hook present but content diverges from canonical.
    pub gym_hook_divergent: bool,
    /// CW-4.1: host memory sharing is durably revoked (reported as `revoked`,
    /// never as `bootstrap-missing`).
    pub memory_revoked: bool,
    /// CW-4.1: authorized memory-only managed host whose owned block is missing.
    pub memory_only_missing: bool,
    /// CW-4.1: authorized memory-only managed host whose owned block failed
    /// full-block SHA-256 verification or is in conflict.
    pub memory_only_conflict: bool,
}

impl DriftReport {
    pub fn is_clean(&self) -> bool {
        !self.mcp_missing
            && !self.mcp_stale_path
            && !self.mcp_stale_env
            && !self.bootstrap_missing
            && !self.bootstrap_stale
            && !self.memory_broken
            && !self.memory_wrong_target
            && !self.skills_broken
            && !self.skills_wrong_target
            && !self.recursive_symlink_in_memory
            && !self.gym_hook_missing
            && !self.gym_hook_divergent
            && !self.memory_only_missing
            && !self.memory_only_conflict
    }

    pub fn issue_count(&self) -> usize {
        [
            self.mcp_missing,
            self.mcp_stale_path,
            self.mcp_stale_env,
            self.bootstrap_missing,
            self.bootstrap_stale,
            self.memory_broken,
            self.memory_wrong_target,
            self.skills_broken,
            self.skills_wrong_target,
            self.recursive_symlink_in_memory,
            self.gym_hook_missing,
            self.gym_hook_divergent,
            self.memory_only_missing,
            self.memory_only_conflict,
        ]
        .iter()
        .filter(|x| **x)
        .count()
    }

    pub fn issues_human(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.mcp_missing {
            out.push("mcp-missing");
        }
        if self.mcp_stale_path {
            out.push("mcp-stale-command");
        }
        if self.mcp_stale_env {
            out.push("mcp-stale-env");
        }
        if self.bootstrap_missing {
            out.push("bootstrap-missing");
        }
        if self.bootstrap_stale {
            out.push("bootstrap-stale");
        }
        if self.memory_broken {
            out.push("memory-symlink-broken");
        }
        if self.memory_wrong_target {
            out.push("memory-symlink-wrong-target");
        }
        if self.skills_broken {
            out.push("skills-symlink-broken");
        }
        if self.skills_wrong_target {
            out.push("skills-symlink-wrong-target");
        }
        if self.recursive_symlink_in_memory {
            out.push("recursive-symlink-in-memory");
        }
        if self.gym_hook_missing {
            out.push("gym-hook-missing");
        }
        if self.gym_hook_divergent {
            out.push("gym-hook-divergent");
        }
        if self.memory_only_missing {
            out.push("memory-only-missing");
        }
        if self.memory_only_conflict {
            out.push("memory-only-conflict");
        }
        out
    }
}

/// Audit one target. `home` is the OS-level $HOME (where CLI dotdirs
/// live), `makakoo_home` is `$MAKAKOO_HOME` (where data/auto-memory and
/// skills-shared live). The two are usually different — the canonical
/// memory dir is at `$MAKAKOO_HOME/data/auto-memory` not
/// `$HOME/data/auto-memory`. Read-only — never modifies anything.
pub fn audit(
    home: &Path,
    makakoo_home: &Path,
    target: McpTarget,
    spec: &McpServerSpec,
) -> Result<DriftReport> {
    let mut r = DriftReport {
        target: Some(target),
        ..Default::default()
    };

    let path_env = PathEnv::for_home(home.to_path_buf(), makakoo_home.to_path_buf());
    // Fail closed using the exact same strict HOME-scoped reader as the writers.
    let state = crate::infect::memory::state::load_state_readonly(
        &path_env.home,
        path_env.xdg_state_home(),
    )?;
    let name_lc = target.short_name().to_ascii_lowercase();
    let revoked_memory = state.is_revoked(&name_lc);
    r.memory_revoked = revoked_memory;

    // -- Bootstrap presence (strictly distinct from `makakoo:infect-memory`) --
    let bootstrap = home.join(target.bootstrap_rel_path());
    let global_state = inspect_global_bootstrap_block(&bootstrap, target, makakoo_home);

    if !revoked_memory {
        match global_state {
            GlobalBootstrapState::PresentClean => {}
            GlobalBootstrapState::PresentStale => {
                r.bootstrap_stale = true;
            }
            GlobalBootstrapState::Absent => {
                // If this host is an authorized memory-only managed host
                // (recorded in the ledger, not revoked, no global bootstrap),
                // audit ONLY its memory-only block via full-block SHA-256 hash
                // so watchdog performs consent-checked scoped repair instead of
                // clobbering it with `infect --global`.
                if state.find_entry_for_host(&name_lc).is_some() {
                    if let Some(mem_host) = MemoryHost::parse(&name_lc) {
                        let v = verify_one_host(&path_env, mem_host, &state);
                        match v.status {
                            VerifyStatus::Configured if v.up_to_date => {}
                            VerifyStatus::Configured | VerifyStatus::Missing => {
                                r.memory_only_missing = true;
                            }
                            VerifyStatus::Unsupported => {}
                            VerifyStatus::Conflict
                            | VerifyStatus::NotOwned
                            | VerifyStatus::RevokedBlockPresent
                            | VerifyStatus::Revoked
                            | VerifyStatus::Refused => r.memory_only_conflict = true,
                        }
                        return Ok(r);
                    }
                }
                r.bootstrap_missing = true;
            }
        }
    }

    // -- MCP entry -----------------------------------------------------
    let mcp_path = target.config_path_for_home(home);
    if !mcp_path.exists() {
        r.mcp_missing = true;
    } else {
        match check_mcp_entry(home, makakoo_home, &target, spec) {
            McpEntryStatus::Missing => r.mcp_missing = true,
            McpEntryStatus::StaleCommand => r.mcp_stale_path = true,
            McpEntryStatus::StaleEnv => r.mcp_stale_env = true,
            McpEntryStatus::Ok => {}
        }
    }

    // -- Memory symlink ------------------------------------------------
    if !revoked_memory {
        if let Some(mempath) = target.memory_path_for_home(home, makakoo_home) {
            let canonical = makakoo_home.join("data").join("auto-memory");
            match symlink_status(&mempath, &canonical) {
                SymlinkStatus::Missing => {} // intentionally not present
                SymlinkStatus::BrokenOrAbsent => r.memory_broken = true,
                SymlinkStatus::WrongTarget => r.memory_wrong_target = true,
                SymlinkStatus::Ok => {}
            }
            // Recursive child symlink inside the canonical dir.
            let recursive = canonical.join("auto-memory");
            if recursive.is_symlink()
                || recursive.exists()
                    && fs::symlink_metadata(&recursive)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false)
            {
                r.recursive_symlink_in_memory = true;
            }
        }
    }

    // -- Skills symlink (only some CLIs use it) ------------------------
    if let Some(rel) = target.skills_rel_path() {
        let skpath = home.join(rel);
        let canonical = makakoo_home.join("skills-shared");
        match symlink_status(&skpath, &canonical) {
            SymlinkStatus::Missing => {}
            SymlinkStatus::BrokenOrAbsent => r.skills_broken = true,
            SymlinkStatus::WrongTarget => r.skills_wrong_target = true,
            SymlinkStatus::Ok => {}
        }
    }

    // -- GYM error-funnel hook (only CLIs with JS Stop-hook surface) ---
    if let Some(slot) = gym_hook_slot_for_target(&target) {
        use crate::infect::hooks::{audit_hook, HookDriftState};
        match audit_hook(slot, home) {
            HookDriftState::NotApplicable | HookDriftState::Clean => {}
            HookDriftState::Missing => r.gym_hook_missing = true,
            HookDriftState::Divergent => r.gym_hook_divergent = true,
        }
    }

    Ok(r)
}

/// Map an `McpTarget` to its `HookSlot` if one exists. Codex, Qwen,
/// Cursor, Vibe return `None` (documented gap — see hooks.rs).
fn gym_hook_slot_for_target(target: &McpTarget) -> Option<&'static crate::infect::hooks::HookSlot> {
    use crate::infect::hooks::HOOK_SLOTS;
    let name = target.short_name();
    HOOK_SLOTS.iter().find(|s| s.name == name)
}

/// Audit every target. Fails closed if the HOME-scoped revocation state is
/// invalid or unreadable.
pub fn audit_all(
    home: &Path,
    makakoo_home: &Path,
    spec: &McpServerSpec,
) -> Result<Vec<DriftReport>> {
    let mut out = Vec::with_capacity(McpTarget::all().len());
    for t in McpTarget::all() {
        out.push(audit(home, makakoo_home, *t, spec)?);
    }
    Ok(out)
}

/// Apply repairs derived from a previous audit. Fails closed if the HOME-scoped
/// revocation state is invalid or unreadable.
pub fn repair_symlinks(
    home: &Path,
    makakoo_home: &Path,
    target: McpTarget,
    drift: &DriftReport,
) -> Result<Vec<String>> {
    let mut actions = Vec::new();

    // Recursive symlink in shared auto-memory — kill it.
    if drift.recursive_symlink_in_memory {
        let recursive = makakoo_home
            .join("data")
            .join("auto-memory")
            .join("auto-memory");
        if fs::remove_file(&recursive).is_ok() {
            actions.push(format!("removed recursive symlink {}", recursive.display()));
        }
    }

    let path_env = PathEnv::for_home(home.to_path_buf(), makakoo_home.to_path_buf());
    let state = crate::infect::memory::state::load_state_readonly(
        &path_env.home,
        path_env.xdg_state_home(),
    )?;
    let revoked_memory = state.is_revoked(target.short_name());

    if !revoked_memory && (drift.memory_broken || drift.memory_wrong_target) {
        if let Some(mempath) = target.memory_path_for_home(home, makakoo_home) {
            let canonical = makakoo_home.join("data").join("auto-memory");
            if let Err(e) = recreate_symlink(&mempath, &canonical) {
                actions.push(format!(
                    "FAILED to repair memory symlink {}: {}",
                    mempath.display(),
                    e
                ));
            } else {
                actions.push(format!(
                    "repointed {} → {}",
                    mempath.display(),
                    canonical.display()
                ));
            }
        }
    }

    if drift.skills_broken || drift.skills_wrong_target {
        if let Some(rel) = target.skills_rel_path() {
            let skpath = home.join(rel);
            let canonical = makakoo_home.join("skills-shared");
            if let Err(e) = recreate_symlink(&skpath, &canonical) {
                actions.push(format!(
                    "FAILED to repair skills symlink {}: {}",
                    skpath.display(),
                    e
                ));
            } else {
                actions.push(format!(
                    "repointed {} → {}",
                    skpath.display(),
                    canonical.display()
                ));
            }
        }
    }

    Ok(actions)
}

// ─────────────────────────────────────────────────────────────────────
// helpers
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
enum McpEntryStatus {
    Missing,
    StaleCommand,
    StaleEnv,
    Ok,
}

/// Read the target's MCP config and check whether the harvey entry
/// matches `spec`. Reuses the adapter's sync function in dry-run mode
/// for the source of truth — that way the audit + the repair use the
/// same comparison logic and can never disagree.
fn check_mcp_entry(
    home: &Path,
    makakoo_home: &Path,
    target: &McpTarget,
    spec: &McpServerSpec,
) -> McpEntryStatus {
    use crate::infect::mcp::{ChangeKind, SyncOutcome};
    let outcome = crate::infect::mcp::sync_one(home, makakoo_home, target, spec, true);
    match outcome {
        SyncOutcome::Unchanged => McpEntryStatus::Ok,
        SyncOutcome::WouldChange {
            kind: ChangeKind::Add,
        } => McpEntryStatus::Missing,
        SyncOutcome::WouldChange {
            kind: ChangeKind::Update,
        } => McpEntryStatus::StaleCommand,
        // Skipped / errored / Added (not in dry-run) → treat as missing
        // so the report nudges the user to run repair.
        _ => McpEntryStatus::Missing,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SymlinkStatus {
    /// Path does not exist. Caller decides whether that's a problem.
    Missing,
    /// Path exists but is a dangling symlink (target gone).
    BrokenOrAbsent,
    /// Symlink points somewhere other than `canonical`.
    WrongTarget,
    /// Symlink is correct and target exists.
    Ok,
}

fn symlink_status(path: &Path, canonical: &Path) -> SymlinkStatus {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return SymlinkStatus::Missing,
    };
    if meta.file_type().is_symlink() {
        let target = match fs::read_link(path) {
            Ok(t) => t,
            Err(_) => return SymlinkStatus::BrokenOrAbsent,
        };
        let target_resolved = if target.is_absolute() {
            target.clone()
        } else {
            path.parent().unwrap_or(Path::new("/")).join(&target)
        };
        if !target_resolved.exists() {
            return SymlinkStatus::BrokenOrAbsent;
        }
        let normalise = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if normalise(&target_resolved) != normalise(canonical) {
            return SymlinkStatus::WrongTarget;
        }
        SymlinkStatus::Ok
    } else if meta.is_dir() {
        // Real directory where we expected a symlink — likely user-owned
        // content (qwen ships its own skills/, etc.). Don't flag as
        // drift — auto-repair would destroy data. User-managed setups
        // stay user-managed.
        SymlinkStatus::Missing
    } else {
        SymlinkStatus::WrongTarget
    }
}

/// Sibling-aware sym-link recreation. Removes the existing entry
/// (if any), creates parents, makes a fresh link to `canonical`.
fn recreate_symlink(path: &Path, canonical: &Path) -> std::io::Result<()> {
    if path.exists() || path.is_symlink() {
        // remove_file also removes symlinks (broken or otherwise).
        fs::remove_file(path).ok();
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(canonical, path)?;
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(canonical, path)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobalBootstrapState {
    Absent,
    PresentStale,
    PresentClean,
}

/// Inspect `path` for an existing global `harvey:infect-global` bootstrap
/// block (strictly distinct from `makakoo:infect-memory`).
///
/// Distinguishes:
/// - `PresentClean`: exact full-block SHA-256 match against the canonical pointer
/// - `PresentStale`: a `harvey:infect-global` block exists on disk but drifted
/// - `Absent`: file absent, unreadable/malformed, or no global-infect block
fn inspect_global_bootstrap_block(
    path: &Path,
    target: McpTarget,
    makakoo_home: &Path,
) -> GlobalBootstrapState {
    let Ok(bytes) = read_regular_file_bytes(path) else {
        return GlobalBootstrapState::Absent;
    };
    let Ok(raw) = String::from_utf8(bytes) else {
        return GlobalBootstrapState::Absent;
    };
    let canonical = crate::infect::canonical_bootstrap_path(makakoo_home);
    let canonical_exists = canonical.is_file();

    match target {
        McpTarget::OpenCode => {
            let Ok(insp) = inspect_opencode_json(&raw) else {
                return GlobalBootstrapState::Absent;
            };
            let (Some(arr), Some(idx)) = (&insp.instructions_array, insp.legacy_elem_idx) else {
                return GlobalBootstrapState::Absent;
            };
            let elem = &arr.elements[idx];
            let found_slice = &raw[elem.start..elem.end];
            if canonical_exists {
                let expected_entry =
                    render_opencode_entry(&render_pointer_for_opencode(&canonical));
                let Ok(expected_json) = serde_json::to_string(&expected_entry) else {
                    return GlobalBootstrapState::PresentStale;
                };
                if sha256_hex(found_slice.as_bytes()) == sha256_hex(expected_json.as_bytes()) {
                    GlobalBootstrapState::PresentClean
                } else {
                    GlobalBootstrapState::PresentStale
                }
            } else if !found_slice.is_empty() {
                GlobalBootstrapState::PresentClean
            } else {
                GlobalBootstrapState::PresentStale
            }
        }
        _ => {
            let Ok(insp) = inspect_markdown(&raw) else {
                return GlobalBootstrapState::Absent;
            };
            let Some((start, end)) = insp.legacy_span else {
                return GlobalBootstrapState::Absent;
            };
            let found_slice = &raw[start..end];
            if canonical_exists {
                let expected = render_markdown_block(&render_pointer_body(&canonical));
                let expected_trimmed = expected.trim_end_matches('\n');
                if sha256_hex(found_slice.as_bytes()) == sha256_hex(expected_trimmed.as_bytes()) {
                    GlobalBootstrapState::PresentClean
                } else {
                    GlobalBootstrapState::PresentStale
                }
            } else if found_slice.contains('\n') {
                // Legacy fallback when canonical global.md is absent (e.g. isolated
                // pre-v12 unit fixtures): still requires valid paired markers.
                GlobalBootstrapState::PresentClean
            } else {
                GlobalBootstrapState::PresentStale
            }
        }
    }
}

// Drift tests cover Unix symlink behaviour specifically (the MCP
// memory/ + skills/ symlink audit + repair paths only apply where
// the kernel writes real POSIX symlinks). Windows symlink coverage
// belongs to makakoo-platform's Windows adapter tests + the Phase F
// VM smoke, not here.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn spec(home: &Path) -> McpServerSpec {
        let mut env = BTreeMap::new();
        env.insert(
            "MAKAKOO_HOME".to_string(),
            home.to_string_lossy().to_string(),
        );
        env.insert(
            "HARVEY_HOME".to_string(),
            home.to_string_lossy().to_string(),
        );
        env.insert(
            "PYTHONPATH".to_string(),
            home.join("harvey-os").to_string_lossy().to_string(),
        );
        McpServerSpec {
            name: "harvey".to_string(),
            command: "/opt/cargo/bin/makakoo-mcp".to_string(),
            args: vec![],
            env,
            forward_env: vec![],
            prompt: Some("desc".to_string()),
        }
    }

    #[test]
    fn empty_home_reports_missing_bootstrap_and_mcp() {
        let dir = tempdir().unwrap();
        let r = audit(dir.path(), dir.path(), McpTarget::Vibe, &spec(dir.path())).unwrap();
        assert!(r.bootstrap_missing);
        assert!(r.mcp_missing);
        assert!(!r.is_clean());
    }

    #[test]
    fn clean_home_after_sync_is_clean_for_mcp() {
        let dir = tempdir().unwrap();
        // Create the parent dir so adapter runs (Skipped otherwise).
        fs::create_dir_all(dir.path().join(".vibe")).unwrap();
        let s = spec(dir.path());
        // Apply real sync via adapter so the file lives at the right path.
        let path = McpTarget::Vibe.config_path_for_home(dir.path());
        let _ = crate::infect::mcp::adapters::vibe::sync(&path, &s, false);

        // Bootstrap also needs a marker to be considered clean.
        let bp = dir.path().join(McpTarget::Vibe.bootstrap_rel_path());
        if let Some(parent) = bp.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&bp, "intro\n<!-- harvey:infect-global START v9 -->\nbody\n<!-- harvey:infect-global END -->\n")
            .unwrap();

        // Memory symlink to canonical.
        let canonical = dir.path().join("data").join("auto-memory");
        fs::create_dir_all(&canonical).unwrap();
        let mempath = McpTarget::Vibe
            .memory_path_for_home(dir.path(), dir.path())
            .unwrap();
        std::os::unix::fs::symlink(&canonical, &mempath).unwrap();
        // Skills canonical.
        let skills_canonical = dir.path().join("skills-shared");
        fs::create_dir_all(&skills_canonical).unwrap();
        let skills_link = dir.path().join(McpTarget::Vibe.skills_rel_path().unwrap());
        std::os::unix::fs::symlink(&skills_canonical, &skills_link).unwrap();

        let r = audit(dir.path(), dir.path(), McpTarget::Vibe, &s).unwrap();
        assert!(
            r.is_clean(),
            "expected clean drift but got {:?}",
            r.issues_human()
        );
    }

    #[test]
    fn detects_dead_skills_symlink() {
        let dir = tempdir().unwrap();
        let dead_target = dir.path().join("does-not-exist");
        let skills_link = dir.path().join(McpTarget::Vibe.skills_rel_path().unwrap());
        fs::create_dir_all(skills_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&dead_target, &skills_link).unwrap();

        let r = audit(dir.path(), dir.path(), McpTarget::Vibe, &spec(dir.path())).unwrap();
        assert!(r.skills_broken, "report: {:?}", r.issues_human());
    }

    #[test]
    fn detects_recursive_symlink_in_memory() {
        let dir = tempdir().unwrap();
        let canonical = dir.path().join("data").join("auto-memory");
        fs::create_dir_all(&canonical).unwrap();
        let recursive = canonical.join("auto-memory");
        std::os::unix::fs::symlink(&canonical, &recursive).unwrap();
        // Need memory symlink set up so the audit visits the canonical dir.
        let mempath = McpTarget::Vibe
            .memory_path_for_home(dir.path(), dir.path())
            .unwrap();
        fs::create_dir_all(mempath.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&canonical, &mempath).unwrap();

        let r = audit(dir.path(), dir.path(), McpTarget::Vibe, &spec(dir.path())).unwrap();
        assert!(
            r.recursive_symlink_in_memory,
            "report: {:?}",
            r.issues_human()
        );
    }

    #[test]
    fn repair_recreates_dead_skills_symlink() {
        let dir = tempdir().unwrap();
        let dead = dir.path().join("dead");
        let skills_link = dir.path().join(McpTarget::Vibe.skills_rel_path().unwrap());
        fs::create_dir_all(skills_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&dead, &skills_link).unwrap();
        // Canonical exists.
        let canonical = dir.path().join("skills-shared");
        fs::create_dir_all(&canonical).unwrap();

        let drift = DriftReport {
            skills_broken: true,
            ..Default::default()
        };
        let actions = repair_symlinks(dir.path(), dir.path(), McpTarget::Vibe, &drift).unwrap();
        assert!(actions.iter().any(|a| a.contains("repointed")));

        let r = audit(dir.path(), dir.path(), McpTarget::Vibe, &spec(dir.path())).unwrap();
        assert!(
            !r.skills_broken,
            "report after repair: {:?}",
            r.issues_human()
        );
    }

    #[test]
    fn repair_removes_recursive_symlink() {
        let dir = tempdir().unwrap();
        let canonical = dir.path().join("data").join("auto-memory");
        fs::create_dir_all(&canonical).unwrap();
        let recursive = canonical.join("auto-memory");
        std::os::unix::fs::symlink(&canonical, &recursive).unwrap();

        let drift = DriftReport {
            recursive_symlink_in_memory: true,
            ..Default::default()
        };
        let actions = repair_symlinks(dir.path(), dir.path(), McpTarget::Vibe, &drift).unwrap();
        assert!(actions.iter().any(|a| a.contains("removed recursive")));
        assert!(!recursive.exists());
    }

    #[test]
    fn detects_missing_gym_hook_for_claude() {
        // Claude installed (~/.claude exists), hook absent.
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".claude")).unwrap();
        let r = audit(dir.path(), dir.path(), McpTarget::Claude, &spec(dir.path())).unwrap();
        assert!(
            r.gym_hook_missing,
            "expected gym_hook_missing, got: {:?}",
            r.issues_human()
        );
        assert!(r.issues_human().contains(&"gym-hook-missing"));
    }

    #[test]
    fn gym_hook_clean_after_infect_installs_hook() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".claude/hooks")).unwrap();
        // Write canonical content.
        std::fs::write(
            dir.path().join(".claude/hooks/harvey-gym-error.js"),
            crate::infect::hooks::GYM_HOOK_SOURCE,
        )
        .unwrap();
        let r = audit(dir.path(), dir.path(), McpTarget::Claude, &spec(dir.path())).unwrap();
        assert!(!r.gym_hook_missing);
        assert!(!r.gym_hook_divergent);
    }

    #[test]
    fn detects_divergent_gym_hook() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".claude/hooks")).unwrap();
        std::fs::write(
            dir.path().join(".claude/hooks/harvey-gym-error.js"),
            b"// stale content",
        )
        .unwrap();
        let r = audit(dir.path(), dir.path(), McpTarget::Claude, &spec(dir.path())).unwrap();
        assert!(r.gym_hook_divergent);
    }

    #[test]
    fn gym_hook_not_audited_for_cli_without_hook_surface() {
        // Codex has no HookSlot — hook fields always false.
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".codex")).unwrap();
        let r = audit(dir.path(), dir.path(), McpTarget::Codex, &spec(dir.path())).unwrap();
        assert!(!r.gym_hook_missing);
        assert!(!r.gym_hook_divergent);
    }

    #[test]
    fn drift_audit_fails_closed_on_corrupt_or_incomplete_revocation_state() {
        let dir = tempdir().unwrap();
        let state_path = crate::infect::memory::state::state_file_path(dir.path(), None);
        fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        fs::write(&state_path, r#"{"schemaVersion": 1}"#).unwrap();

        let err = audit(dir.path(), dir.path(), McpTarget::Claude, &spec(dir.path())).unwrap_err();
        assert!(
            err.to_string().contains("malformed") || err.to_string().contains("incomplete"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn drift_audit_keeps_memory_only_and_global_markers_distinct_and_checks_full_hash() {
        let dir = tempdir().unwrap();
        let canonical = crate::infect::canonical_bootstrap_path(dir.path());
        fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        fs::write(&canonical, "# Canonical bootstrap\n").unwrap();

        let claude_md = dir.path().join(".claude/CLAUDE.md");
        fs::create_dir_all(claude_md.parent().unwrap()).unwrap();

        // 1. Only a `makakoo:infect-memory` block (with no ledger entry) must NOT satisfy global bootstrap.
        fs::write(
            &claude_md,
            "<!-- makakoo:infect-memory START v1 -->\nmemory only\n<!-- makakoo:infect-memory END -->\n",
        )
        .unwrap();
        let r1 = audit(dir.path(), dir.path(), McpTarget::Claude, &spec(dir.path())).unwrap();
        assert!(
            r1.bootstrap_missing,
            "makakoo:infect-memory must never masquerade as harvey:infect-global"
        );

        // 2. A damaged global block retaining the marker substring must NOT count as clean
        //    and is distinguished as `bootstrap-stale` (present on disk, drifted).
        fs::write(
            &claude_md,
            "<!-- harvey:infect-global START v12 -->\ndamaged body\n<!-- harvey:infect-global END -->\n",
        )
        .unwrap();
        let r2 = audit(dir.path(), dir.path(), McpTarget::Claude, &spec(dir.path())).unwrap();
        assert!(
            r2.bootstrap_stale && !r2.bootstrap_missing && !r2.is_clean(),
            "damaged global block retaining marker substring must report bootstrap-stale"
        );

        // 3. Exact canonical global pointer block passes full-hash check.
        let exact = render_markdown_block(&render_pointer_body(&canonical));
        fs::write(&claude_md, exact).unwrap();
        let r3 = audit(dir.path(), dir.path(), McpTarget::Claude, &spec(dir.path())).unwrap();
        assert!(
            !r3.bootstrap_missing && !r3.bootstrap_stale,
            "exact canonical global pointer block must pass full-hash check"
        );
    }

    #[test]
    fn drift_audit_reports_revoked_host_as_revoked_never_missing() {
        let dir = tempdir().unwrap();
        crate::infect::memory::state::mutate_state(dir.path(), None, |st| {
            st.set_revoked("codex", "uninfect-memory-only");
            Ok(())
        })
        .unwrap();

        let r = audit(dir.path(), dir.path(), McpTarget::Codex, &spec(dir.path())).unwrap();
        assert!(r.memory_revoked);
        assert!(
            !r.bootstrap_missing,
            "revoked host must never be reported as bootstrap-missing"
        );
    }

    #[test]
    fn issue_count_matches_human_list() {
        let r = DriftReport {
            mcp_missing: true,
            skills_broken: true,
            recursive_symlink_in_memory: true,
            ..Default::default()
        };
        assert_eq!(r.issue_count(), 3);
        assert_eq!(r.issues_human().len(), 3);
    }
}
