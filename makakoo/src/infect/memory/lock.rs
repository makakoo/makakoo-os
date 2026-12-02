//! Per-resolved-file lock using `create_new` (`O_CREAT | O_EXCL`) with
//! host/PID/start-time owner records and race-safe dead-owner recovery.
//!
//! Contracts (CW-0.3 §3):
//! - Lock files live under `$MAKAKOO_HOME/state/locks/<sha256(real_path)>.lock`
//!   (directory mode `0700`, lock file mode `0600`).
//! - Never steal a live owner, a foreign-host lock, or an unverifiable lock.
//! - Dead-owner recovery verifies the owner's PID + process start identity
//!   inside a short-lived `.recover` lock so concurrent reclaimers cannot
//!   unlink a freshly acquired live lock.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

use super::safe_fs::{ensure_private_dir, sha256_hex};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
pub const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(20);

static LOCK_TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Active lock tokens held by the current process so a live in-process holder
/// is never mistaken for an abandoned lock.
static ACTIVE_OWNERS: Lazy<Mutex<HashSet<String>>> = Lazy::new(|| Mutex::new(HashSet::new()));

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LockOwner {
    pub host_identity: String,
    pub pid: u32,
    pub process_start_identity: String,
    pub token: String,
    pub acquired_at: String,
}

/// Exclusive lock guard for one resolved target path. Automatically releases
/// the lock file on drop if its token still matches this owner.
#[derive(Debug)]
pub struct ResolvedFileLock {
    lock_path: PathBuf,
    owner: LockOwner,
}

impl ResolvedFileLock {
    /// Acquire the lock for `resolved_real_path` under `$MAKAKOO_HOME/state/locks/`.
    pub fn acquire_for_path(
        makakoo_home: &Path,
        resolved_real_path: &Path,
    ) -> Result<Self> {
        Self::acquire_for_path_with_timeout(makakoo_home, resolved_real_path, DEFAULT_LOCK_TIMEOUT)
    }

    /// Acquire the lock for `resolved_real_path` with a custom timeout.
    pub fn acquire_for_path_with_timeout(
        makakoo_home: &Path,
        resolved_real_path: &Path,
        timeout: Duration,
    ) -> Result<Self> {
        let key = sha256_hex(resolved_real_path.to_string_lossy().as_bytes());
        let lock_dir = lock_dir_path(makakoo_home)?;
        let lock_path = lock_dir.join(format!("{key}.lock"));
        Self::acquire_lock_file(&lock_path, timeout)
    }

    /// Acquire the lock protecting the Makakoo memory-infect state file itself.
    pub fn acquire_for_state(makakoo_home: &Path) -> Result<Self> {
        let lock_dir = lock_dir_path(makakoo_home)?;
        let lock_path = lock_dir.join("memory-infect-state.lock");
        Self::acquire_lock_file(&lock_path, DEFAULT_LOCK_TIMEOUT)
    }

    /// Acquire a specific lock file path using `create_new` + dead-owner recovery.
    pub fn acquire_lock_file(lock_path: &Path, timeout: Duration) -> Result<Self> {
        if let Some(parent) = lock_path.parent() {
            ensure_private_dir(parent)?;
        }
        let host_identity = current_host_identity()?;
        let pid = std::process::id();
        let process_start_identity = match check_process_identity(pid) {
            ProcessCheck::Alive(id) => id,
            _ => bail!("could not verify current process start identity for locking"),
        };

        let deadline = Instant::now() + timeout;
        loop {
            let owner = build_owner(&host_identity, pid, &process_start_identity);
            match try_create_lock_file(lock_path, &owner) {
                Ok(true) => {
                    if let Ok(mut set) = ACTIVE_OWNERS.lock() {
                        set.insert(owner.token.clone());
                    }
                    return Ok(Self {
                        lock_path: lock_path.to_path_buf(),
                        owner,
                    });
                }
                Ok(false) => {
                    // Already exists — inspect existing owner.
                }
                Err(e) => return Err(e),
            }

            match inspect_existing_lock(lock_path)? {
                LockInspection::Missing => {
                    // Disappeared concurrently; retry immediately.
                    continue;
                }
                LockInspection::Unverifiable(reason) => {
                    bail!(
                        "refusing to steal unverifiable lock {}: {reason}",
                        lock_path.display()
                    );
                }
                LockInspection::Owned(existing) => {
                    if existing.host_identity != host_identity {
                        bail!(
                            "lock {} belongs to another host ({})",
                            lock_path.display(),
                            existing.host_identity
                        );
                    }
                    if is_owner_dead(&existing, pid, &process_start_identity)? {
                        let recovered = recover_dead_lock(
                            lock_path,
                            &existing,
                            &host_identity,
                            pid,
                            &process_start_identity,
                        )?;
                        if recovered {
                            if Instant::now() >= deadline {
                                bail!(
                                    "timed out waiting for lock {} after dead-owner recovery",
                                    lock_path.display()
                                );
                            }
                            continue;
                        }
                    }
                }
            }

            if Instant::now() >= deadline {
                bail!("timed out waiting for lock {}", lock_path.display());
            }
            std::thread::sleep(LOCK_RETRY_INTERVAL);
        }
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    #[cfg(test)]
    pub fn owner(&self) -> &LockOwner {
        &self.owner
    }
}

impl Drop for ResolvedFileLock {
    fn drop(&mut self) {
        if let Ok(LockInspection::Owned(current)) = inspect_existing_lock(&self.lock_path) {
            if current.token == self.owner.token {
                let _ = fs::remove_file(&self.lock_path);
            }
        }
        if let Ok(mut set) = ACTIVE_OWNERS.lock() {
            set.remove(&self.owner.token);
        }
    }
}

fn lock_dir_path(makakoo_home: &Path) -> Result<PathBuf> {
    let state_dir = makakoo_home.join("state");
    ensure_private_dir(&state_dir)?;
    let lock_dir = state_dir.join("locks");
    ensure_private_dir(&lock_dir)?;
    Ok(lock_dir)
}

fn build_owner(host_identity: &str, pid: u32, process_start_identity: &str) -> LockOwner {
    let seq = LOCK_TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    LockOwner {
        host_identity: host_identity.to_string(),
        pid,
        process_start_identity: process_start_identity.to_string(),
        token: format!("{pid}-{nanos}-{seq}"),
        acquired_at: Utc::now().to_rfc3339(),
    }
}

fn try_create_lock_file(lock_path: &Path, owner: &LockOwner) -> Result<bool> {
    let payload = serde_json::to_vec(owner).context("failed to serialize lock owner")?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(lock_path) {
        Ok(mut f) => {
            if let Err(e) = f.write_all(&payload).and_then(|()| f.sync_all()) {
                let _ = fs::remove_file(lock_path);
                return Err(e).with_context(|| {
                    format!("failed to write lock file {}", lock_path.display())
                });
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e).with_context(|| format!("failed to create lock {}", lock_path.display())),
    }
}

enum LockInspection {
    Missing,
    Owned(LockOwner),
    Unverifiable(String),
}

fn inspect_existing_lock(lock_path: &Path) -> Result<LockInspection> {
    let meta = match fs::symlink_metadata(lock_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LockInspection::Missing),
        Err(e) => bail!("cannot stat lock {}: {e}", lock_path.display()),
    };
    if meta.file_type().is_symlink() {
        bail!("refusing symlinked lock file {}", lock_path.display());
    }
    if !meta.file_type().is_file() {
        bail!("refusing non-regular lock file {}", lock_path.display());
    }

    let raw = match fs::read(lock_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LockInspection::Missing),
        Err(e) => bail!("cannot read lock {}: {e}", lock_path.display()),
    };
    if raw.is_empty() {
        // Could be a peer mid-write right after O_CREAT; wait a tick and re-read once.
        std::thread::sleep(Duration::from_millis(10));
        let retry = match fs::read(lock_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LockInspection::Missing)
            }
            Err(e) => bail!("cannot re-read lock {}: {e}", lock_path.display()),
        };
        if retry.is_empty() {
            return Ok(LockInspection::Unverifiable("empty lock record".into()));
        }
        return parse_lock_owner(&retry);
    }
    parse_lock_owner(&raw)
}

fn parse_lock_owner(raw: &[u8]) -> Result<LockInspection> {
    match serde_json::from_slice::<LockOwner>(raw) {
        Ok(owner)
            if !owner.host_identity.is_empty()
                && owner.pid > 0
                && !owner.process_start_identity.is_empty()
                && !owner.token.is_empty() =>
        {
            Ok(LockInspection::Owned(owner))
        }
        Ok(_) => Ok(LockInspection::Unverifiable(
            "incomplete lock owner fields".into(),
        )),
        Err(e) => Ok(LockInspection::Unverifiable(format!(
            "invalid lock JSON: {e}"
        ))),
    }
}

fn is_owner_dead(
    existing: &LockOwner,
    my_pid: u32,
    my_start_identity: &str,
) -> Result<bool> {
    if existing.pid == my_pid {
        let active = ACTIVE_OWNERS
            .lock()
            .map(|s| s.contains(&existing.token))
            .unwrap_or(true);
        if active {
            return Ok(false);
        }
        if existing.process_start_identity != my_start_identity {
            return Ok(true);
        }
        // Same process + same start identity, but token not active => abandoned.
        return Ok(true);
    }

    match check_process_identity(existing.pid) {
        ProcessCheck::Dead => Ok(true),
        ProcessCheck::Alive(current_start) => {
            Ok(current_start != existing.process_start_identity)
        }
        ProcessCheck::Unverifiable => {
            bail!(
                "cannot verify whether lock owner pid {} is alive; refusing to steal lock",
                existing.pid
            )
        }
    }
}

/// Race-safe dead-owner recovery: acquire `<lock>.recover` via `create_new`,
/// re-read `<lock>` to confirm the exact dead token is still there, then unlink.
fn recover_dead_lock(
    lock_path: &Path,
    dead_owner: &LockOwner,
    host_identity: &str,
    pid: u32,
    process_start_identity: &str,
) -> Result<bool> {
    let recover_path = PathBuf::from(format!("{}.recover", lock_path.display()));
    let recover_owner = build_owner(host_identity, pid, process_start_identity);

    let acquired = match try_create_lock_file(&recover_path, &recover_owner)? {
        true => true,
        false => {
            // Check if the recovery lock itself belongs to a dead process.
            if let LockInspection::Owned(other_rec) = inspect_existing_lock(&recover_path)? {
                if other_rec.host_identity == host_identity
                    && is_owner_dead(&other_rec, pid, process_start_identity).unwrap_or(false)
                {
                    let _ = fs::remove_file(&recover_path);
                }
            }
            false
        }
    };

    if !acquired {
        return Ok(false);
    }

    let removed = match inspect_existing_lock(lock_path)? {
        LockInspection::Owned(current) if current.token == dead_owner.token => {
            fs::remove_file(lock_path).is_ok()
        }
        _ => false,
    };

    let _ = fs::remove_file(&recover_path);
    Ok(removed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProcessCheck {
    Dead,
    Alive(String),
    Unverifiable,
}

pub(crate) fn current_host_identity() -> Result<String> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
        if rc != 0 {
            bail!(
                "gethostname failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let name = String::from_utf8_lossy(&buf[..end]).trim().to_string();
        if name.is_empty() {
            bail!("empty hostname");
        }
        Ok(name)
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .map_err(|_| anyhow::anyhow!("cannot determine host identity"))
    }
}

pub(crate) fn check_process_identity(pid: u32) -> ProcessCheck {
    if pid == 0 {
        return ProcessCheck::Unverifiable;
    }

    #[cfg(unix)]
    {
        let pid_t = match libc::pid_t::try_from(pid) {
            Ok(p) => p,
            Err(_) => return ProcessCheck::Dead,
        };
        let rc = unsafe { libc::kill(pid_t, 0) };
        if rc != 0 {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => ProcessCheck::Dead,
                Some(libc::EPERM) => ProcessCheck::Unverifiable,
                _ => ProcessCheck::Unverifiable,
            };
        }

        #[cfg(target_os = "macos")]
        {
            let output = std::process::Command::new("/bin/ps")
                .args(["-o", "lstart=", "-p", &pid.to_string()])
                .output();
            match output {
                Ok(out) if out.status.success() => {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !s.is_empty() {
                        return ProcessCheck::Alive(s);
                    }
                    // Empty output: check whether the process just exited.
                    let recheck = unsafe { libc::kill(pid_t, 0) };
                    if recheck != 0
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                    {
                        ProcessCheck::Dead
                    } else {
                        ProcessCheck::Unverifiable
                    }
                }
                _ => {
                    let recheck = unsafe { libc::kill(pid_t, 0) };
                    if recheck != 0
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                    {
                        ProcessCheck::Dead
                    } else {
                        ProcessCheck::Unverifiable
                    }
                }
            }
        }

        #[cfg(target_os = "linux")]
        {
            match fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => {
                    // Field 2 (comm) is enclosed in parentheses and may contain spaces/parens.
                    if let Some(close_idx) = stat.rfind(')') {
                        let rest = stat[close_idx + 1..].trim();
                        // After comm (field 2), index 0 is field 3 (state); field 22 (starttime) is index 19.
                        if let Some(starttime) = rest.split_whitespace().nth(19) {
                            return ProcessCheck::Alive(starttime.to_string());
                        }
                    }
                    ProcessCheck::Unverifiable
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => ProcessCheck::Dead,
                Err(_) => ProcessCheck::Unverifiable,
            }
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            ProcessCheck::Unverifiable
        }
    }

    #[cfg(not(unix))]
    {
        let _ = pid;
        ProcessCheck::Unverifiable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn live_lock_is_never_stolen_and_times_out() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("AGENTS.md");
        let guard = ResolvedFileLock::acquire_for_path(tmp.path(), &target).unwrap();
        let err = ResolvedFileLock::acquire_for_path_with_timeout(
            tmp.path(),
            &target,
            Duration::from_millis(80),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
        let lock_path = guard.lock_path().to_path_buf();
        assert!(lock_path.exists());
        drop(guard);
        assert!(!lock_path.exists(), "lock file must be removed on drop");
    }

    #[test]
    fn dead_owner_lock_is_recovered() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("CLAUDE.md");
        let lock_dir = lock_dir_path(tmp.path()).unwrap();
        let key = sha256_hex(target.to_string_lossy().as_bytes());
        let lock_path = lock_dir.join(format!("{key}.lock"));

        // Spawn a short-lived child and wait for it to exit to obtain a guaranteed dead PID.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();

        let stale = LockOwner {
            host_identity: current_host_identity().unwrap(),
            pid: dead_pid,
            process_start_identity: "stale-start".into(),
            token: "dead-token".into(),
            acquired_at: Utc::now().to_rfc3339(),
        };
        fs::write(&lock_path, serde_json::to_vec(&stale).unwrap()).unwrap();

        let guard = ResolvedFileLock::acquire_for_path_with_timeout(
            tmp.path(),
            &target,
            Duration::from_secs(2),
        )
        .expect("dead-owner lock should be recovered");
        assert_ne!(guard.owner().token, "dead-token");
        drop(guard);
        assert!(!lock_path.exists());
    }

    #[test]
    fn foreign_host_lock_is_never_stolen() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("GEMINI.md");
        let lock_dir = lock_dir_path(tmp.path()).unwrap();
        let key = sha256_hex(target.to_string_lossy().as_bytes());
        let lock_path = lock_dir.join(format!("{key}.lock"));

        let foreign = LockOwner {
            host_identity: "some-other-host.invalid".into(),
            pid: 999_999,
            process_start_identity: "foreign-start".into(),
            token: "foreign-token".into(),
            acquired_at: Utc::now().to_rfc3339(),
        };
        fs::write(&lock_path, serde_json::to_vec(&foreign).unwrap()).unwrap();

        let err = ResolvedFileLock::acquire_for_path_with_timeout(
            tmp.path(),
            &target,
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("another host"),
            "unexpected error: {err}"
        );
        assert!(lock_path.exists(), "foreign lock must remain intact");
    }

    #[test]
    fn unverifiable_corrupt_lock_is_never_stolen() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("opencode.json");
        let lock_dir = lock_dir_path(tmp.path()).unwrap();
        let key = sha256_hex(target.to_string_lossy().as_bytes());
        let lock_path = lock_dir.join(format!("{key}.lock"));

        fs::write(&lock_path, b"not-json-lock-data").unwrap();
        let err = ResolvedFileLock::acquire_for_path_with_timeout(
            tmp.path(),
            &target,
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unverifiable"),
            "unexpected error: {err}"
        );
        assert!(lock_path.exists(), "unverifiable lock must remain intact");
    }
}
