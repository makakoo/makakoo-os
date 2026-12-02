//! Shared tool-neutral per-file lock protocol for AI agent configuration files.
//!
//! # Shared Lock Protocol Specification (v1)
//!
//! Both `makakoo` and Makakoo Desktop implement this protocol so concurrent
//! writers across tools and across multiple `MAKAKOO_HOME` directories never
//! race on the same host configuration file.
//!
//! - **Lock directory:** `${XDG_STATE_HOME:-$HOME/.local/state}/agent-config-locks/`
//!   (mode `0700` on Unix; must not be a symlink).
//! - **Lock file path:** `<lock-dir>/<sha256(realpath)>.lock` where
//!   `<sha256(realpath)>` is the lowercase 64-character hex SHA-256 digest of
//!   the UTF-8 bytes of the target's canonical real path (mode `0600` on Unix).
//! - **Acquisition:** created exclusively via `create_new` (`O_CREAT | O_EXCL | O_NOFOLLOW`).
//! - **Owner record (JSON, v1):**
//!   `{"v":1,"tool":"makakoo","pid":12345,"bootId":"1796118681.171787","startTimeMs":1796242373469}`
//!   - `v`: protocol version integer (`1`). Unknown versions are unverifiable.
//!   - `tool`: non-empty writer identifier (`"makakoo"`, `"desktop"`, etc.).
//!   - `pid`: positive OS process ID (`> 0`).
//!   - `bootId`: current OS boot identifier:
//!     - macOS: `sysctl([CTL_KERN, KERN_BOOTTIME])` `timeval` formatted as `<tv_sec>.<tv_usec:06>`.
//!     - Linux: trimmed UTF-8 text of `/proc/sys/kernel/random/boot_id`.
//!     - Windows: `"windows"` (free locks are acquirable; stealing is disabled).
//!   - `startTimeMs`: process start timestamp in milliseconds (`u64`):
//!     - macOS: `sysctl([CTL_KERN, KERN_PROC, KERN_PROC_PID, pid])` `kinfo_proc`
//!       `kp_proc.p_un.__p_starttime` converted as `tv_sec * 1000 + tv_usec / 1000`.
//!     - Linux: `/proc/<pid>/stat` field 22 (`starttime` ticks since boot, after
//!       the last `')'`) converted as `ticks * 1000 / sysconf(_SC_CLK_TCK)`.
//!     - Windows: acquisition epoch ms (informational; stealing is disabled).
//! - **Liveness & stale recovery:**
//!   - Same-process threads register `(lock_path, pid)` in an in-process map
//!     before `create_new` and release after `unlink`, so sibling threads wait
//!     and never steal their own process's lock.
//!   - On Unix, an owner is **live** iff `bootId` equals the current boot and
//!     `pid` is alive with matching `startTimeMs`. A different `bootId`, a dead
//!     `pid`, or a recycled `pid` with a different `startTimeMs` is **dead**.
//!   - Dead locks are reclaimed atomically by renaming `<lock>` to a unique
//!     sibling `<lock>.stale.<pid>.<uuid>`, re-reading and verifying the exact
//!     stale record, then unlinking the claimed file; if the contents changed
//!     before the rename, the file is restored without clobbering and the caller
//!     backs off.
//!   - Unverifiable records (corrupt JSON, empty/torn files, unknown format or
//!     schema version, another tool's incompatible record, permission-denied PID
//!     probes, or any existing lock on Windows) are **never stolen**; waiters
//!     poll until timeout and fail with the lock path and manual removal remedy.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use once_cell::sync::Lazy;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub const LOCK_PROTOCOL_VERSION: u32 = 1;
pub const LOCK_TOOL_NAME: &str = "makakoo";
pub const LOCK_DIR_NAME: &str = "agent-config-locks";
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(20);

/// In-process registry of `(lock_path, owner_pid)` currently held or being
/// created by threads in this process. Registered BEFORE `create_new` and
/// removed AFTER `unlink` on drop so sibling threads never steal a live lock.
static ACTIVE_LOCKS: Lazy<Mutex<HashSet<(PathBuf, u32)>>> =
    Lazy::new(|| Mutex::new(HashSet::new()));

/// Resolve `${XDG_STATE_HOME:-$HOME/.local/state}`.
///
/// Relative `XDG_STATE_HOME` values are ignored per the XDG Base Directory
/// Specification.
pub fn xdg_state_base(home: &Path, xdg_state_home: Option<&Path>) -> PathBuf {
    if let Some(xdg) = xdg_state_home.filter(|p| !p.as_os_str().is_empty() && p.is_absolute()) {
        return xdg.to_path_buf();
    }
    home.join(".local").join("state")
}

/// Shared lock directory: `${XDG_STATE_HOME:-$HOME/.local/state}/agent-config-locks`.
pub fn shared_lock_dir(home: &Path, xdg_state_home: Option<&Path>) -> PathBuf {
    xdg_state_base(home, xdg_state_home).join(LOCK_DIR_NAME)
}

/// Lock file path for a resolved canonical target path.
pub fn lock_path_for_target(
    home: &Path,
    xdg_state_home: Option<&Path>,
    resolved_real_path: &Path,
) -> PathBuf {
    let key = sha256_hex(resolved_real_path.to_string_lossy().as_bytes());
    shared_lock_dir(home, xdg_state_home).join(format!("{key}.lock"))
}

/// Wire format of a v1 lock owner record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LockOwnerRecord {
    pub v: u32,
    pub tool: String,
    pub pid: u32,
    pub boot_id: String,
    pub start_time_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidState {
    Dead,
    Alive { start_time_ms: u64 },
    Unverifiable,
}

/// Injectable runtime seam for deterministic tests (fake clock, fake process
/// table, Windows no-steal simulation, and race hooks) without timing flakes.
pub trait LockRuntime {
    fn boot_id(&self) -> Result<String>;
    fn self_pid(&self) -> u32;
    fn self_start_time_ms(&self) -> Result<u64>;
    fn check_pid(&self, pid: u32) -> PidState;
    fn is_no_steal_platform(&self) -> bool {
        cfg!(windows)
    }
    fn now_ms(&self) -> u64;
    fn sleep(&self, dur: Duration);

    /// Test hook invoked right after `create_new` creates the lock file and
    /// before the JSON owner record is written.
    fn on_after_create_before_write(&self, _lock_path: &Path) {}

    /// Test hook invoked immediately before renaming a dead lock to its unique
    /// claim path during stale-owner recovery.
    fn on_before_steal_rename(&self, _lock_path: &Path) {}
}

/// Production OS runtime backed by `sysctl` (macOS), `/proc` (Linux), or
/// no-steal free-lock acquisition (Windows).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsLockRuntime;

impl LockRuntime for OsLockRuntime {
    fn boot_id(&self) -> Result<String> {
        os_boot_id()
    }

    fn self_pid(&self) -> u32 {
        std::process::id()
    }

    fn self_start_time_ms(&self) -> Result<u64> {
        os_self_start_time_ms()
    }

    fn check_pid(&self, pid: u32) -> PidState {
        os_check_pid(pid)
    }

    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn sleep(&self, dur: Duration) {
        std::thread::sleep(dur);
    }
}

/// Exclusive per-file lock guard using the shared v1 protocol.
#[derive(Debug)]
pub struct ConfigFileLock {
    lock_path: PathBuf,
    owner: LockOwnerRecord,
}

impl ConfigFileLock {
    /// Acquire the shared per-file lock for `resolved_real_path`.
    pub fn acquire_for_path(
        home: &Path,
        xdg_state_home: Option<&Path>,
        resolved_real_path: &Path,
    ) -> Result<Self> {
        Self::acquire_for_path_with_timeout(
            home,
            xdg_state_home,
            resolved_real_path,
            DEFAULT_LOCK_TIMEOUT,
        )
    }

    /// Acquire the shared per-file lock with an explicit timeout.
    pub fn acquire_for_path_with_timeout(
        home: &Path,
        xdg_state_home: Option<&Path>,
        resolved_real_path: &Path,
        timeout: Duration,
    ) -> Result<Self> {
        let lock_path = lock_path_for_target(home, xdg_state_home, resolved_real_path);
        Self::acquire_lock_file_with_runtime(
            &lock_path,
            timeout,
            DEFAULT_LOCK_RETRY_INTERVAL,
            &OsLockRuntime,
        )
    }

    /// Acquire a specific lock file path using the injected [`LockRuntime`].
    pub fn acquire_lock_file_with_runtime<R: LockRuntime>(
        lock_path: &Path,
        timeout: Duration,
        retry_interval: Duration,
        runtime: &R,
    ) -> Result<Self> {
        if let Some(parent) = lock_path.parent() {
            ensure_private_dir(parent)?;
        }

        let boot_id = runtime.boot_id()?;
        let pid = runtime.self_pid();
        if pid == 0 {
            bail!("invalid process id 0 for lock acquisition");
        }
        let start_time_ms = runtime.self_start_time_ms()?;
        let owner = LockOwnerRecord {
            v: LOCK_PROTOCOL_VERSION,
            tool: LOCK_TOOL_NAME.to_string(),
            pid,
            boot_id,
            start_time_ms,
        };

        let key = (lock_path.to_path_buf(), pid);
        let start_ms = runtime.now_ms();
        let deadline_ms = start_ms.saturating_add(timeout.as_millis() as u64);

        loop {
            // Step 1: claim in-process slot BEFORE touching disk so no sibling
            // thread in this process can inspect or steal a mid-creation lock.
            let in_process_claimed = {
                let mut set = ACTIVE_LOCKS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                set.insert(key.clone())
            };

            if !in_process_claimed {
                // Another thread in this same process holds or is creating this lock.
                if runtime.now_ms() >= deadline_ms {
                    bail!(
                        "timed out waiting for lock {} held by another thread in this process (pid {}); \
                         if this lock is truly orphaned after a crash, remove it manually: rm {}",
                        lock_path.display(),
                        pid,
                        lock_path.display()
                    );
                }
                runtime.sleep(retry_interval);
                continue;
            }

            // Step 2: attempt atomic exclusive lock file creation.
            match try_create_lock_file(lock_path, &owner, runtime) {
                Ok(true) => {
                    return Ok(Self {
                        lock_path: lock_path.to_path_buf(),
                        owner,
                    });
                }
                Ok(false) => {
                    // Already exists on disk; release in-process claim before inspecting.
                    release_in_process_claim(&key);
                }
                Err(e) => {
                    release_in_process_claim(&key);
                    return Err(e);
                }
            }

            // Step 3: inspect existing lock file on disk.
            let mut last_unverifiable: Option<String> = None;
            let mut last_live: Option<LockOwnerRecord> = None;
            match inspect_lock_file(lock_path)? {
                LockInspection::Missing => {
                    continue;
                }
                LockInspection::Unverifiable(reason) => {
                    last_unverifiable = Some(reason);
                }
                LockInspection::Valid { record, raw_bytes } => {
                    match classify_liveness(&record, &owner, runtime) {
                        OwnerLiveness::Live => {
                            last_live = Some(record);
                        }
                        OwnerLiveness::Unverifiable(reason) => {
                            last_unverifiable = Some(reason);
                        }
                        OwnerLiveness::Dead => {
                            if try_reclaim_dead_lock(lock_path, &record, &raw_bytes, pid, runtime)?
                            {
                                // Reclaimed the dead lock; retry acquire immediately
                                // unless our budget is already exhausted.
                                if runtime.now_ms() < deadline_ms {
                                    continue;
                                }
                            }
                        }
                    }
                }
            }

            if runtime.now_ms() >= deadline_ms {
                if let Some(reason) = last_unverifiable {
                    bail!(
                        "timed out waiting for unverifiable lock {} ({}); refusing to steal. \
                         Verify no other tool is editing the target file, then remove it manually: rm {}",
                        lock_path.display(),
                        reason,
                        lock_path.display()
                    );
                }
                if let Some(live) = last_live {
                    bail!(
                        "timed out waiting for active lock {} held by tool={} pid={} (bootId={}); \
                         if the owner is no longer running, remove it manually: rm {}",
                        lock_path.display(),
                        live.tool,
                        live.pid,
                        live.boot_id,
                        lock_path.display()
                    );
                }
                bail!(
                    "timed out waiting for lock {}; if no tool is editing the target file, \
                     remove it manually: rm {}",
                    lock_path.display(),
                    lock_path.display()
                );
            }

            runtime.sleep(retry_interval);
        }
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    pub fn owner(&self) -> &LockOwnerRecord {
        &self.owner
    }
}

impl Drop for ConfigFileLock {
    fn drop(&mut self) {
        // Unlink ONLY if the file still carries our exact owner record.
        if let Ok(LockInspection::Valid { record, .. }) = inspect_lock_file(&self.lock_path) {
            if record == self.owner {
                let _ = fs::remove_file(&self.lock_path);
            }
        }
        release_in_process_claim(&(self.lock_path.clone(), self.owner.pid));
    }
}

fn release_in_process_claim(key: &(PathBuf, u32)) {
    let mut set = ACTIVE_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    set.remove(key);
}

fn try_create_lock_file<R: LockRuntime>(
    lock_path: &Path,
    owner: &LockOwnerRecord,
    runtime: &R,
) -> Result<bool> {
    let payload = serde_json::to_vec(owner).context("failed to serialize lock owner record")?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(lock_path) {
        Ok(mut f) => {
            runtime.on_after_create_before_write(lock_path);
            if let Err(e) = f.write_all(&payload).and_then(|()| f.sync_all()) {
                let _ = fs::remove_file(lock_path);
                return Err(e)
                    .with_context(|| format!("failed to write lock file {}", lock_path.display()));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e).with_context(|| format!("failed to create lock {}", lock_path.display())),
    }
}

enum LockInspection {
    Missing,
    Valid {
        record: LockOwnerRecord,
        raw_bytes: Vec<u8>,
    },
    Unverifiable(String),
}

fn inspect_lock_file(lock_path: &Path) -> Result<LockInspection> {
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

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match opts.open(lock_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LockInspection::Missing),
        Err(e) => bail!("cannot open lock {}: {e}", lock_path.display()),
    };
    let fmeta = file
        .metadata()
        .with_context(|| format!("cannot fstat lock {}", lock_path.display()))?;
    if !fmeta.file_type().is_file() {
        bail!("refusing non-regular lock file {}", lock_path.display());
    }
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)
        .with_context(|| format!("cannot read lock {}", lock_path.display()))?;

    if raw.is_empty() {
        return Ok(LockInspection::Unverifiable("empty lock record".into()));
    }
    match serde_json::from_slice::<LockOwnerRecord>(&raw) {
        Ok(record) => {
            if record.v != LOCK_PROTOCOL_VERSION {
                return Ok(LockInspection::Unverifiable(format!(
                    "unsupported lock protocol version {}",
                    record.v
                )));
            }
            if record.tool.trim().is_empty() || record.pid == 0 || record.boot_id.trim().is_empty()
            {
                return Ok(LockInspection::Unverifiable(
                    "incomplete lock owner record".into(),
                ));
            }
            Ok(LockInspection::Valid {
                record,
                raw_bytes: raw,
            })
        }
        Err(e) => Ok(LockInspection::Unverifiable(format!(
            "unrecognized or corrupt lock record: {e}"
        ))),
    }
}

enum OwnerLiveness {
    Live,
    Dead,
    Unverifiable(String),
}

fn classify_liveness<R: LockRuntime>(
    existing: &LockOwnerRecord,
    self_owner: &LockOwnerRecord,
    runtime: &R,
) -> OwnerLiveness {
    if runtime.is_no_steal_platform() {
        return OwnerLiveness::Unverifiable(format!(
            "cannot verify owner pid {} on Windows (stealing disabled)",
            existing.pid
        ));
    }
    if existing.boot_id == "windows" {
        return OwnerLiveness::Unverifiable(format!(
            "lock owned by non-verifiable platform record (tool={}, pid={})",
            existing.tool, existing.pid
        ));
    }
    if existing.boot_id != self_owner.boot_id {
        return OwnerLiveness::Dead;
    }

    // Same boot: check live process identity.
    if existing.pid == self_owner.pid {
        if existing.start_time_ms == self_owner.start_time_ms {
            // Same process & same start time: check whether this process holds it.
            // Note: ACTIVE_LOCKS is checked in the main loop before inspecting disk;
            // if another thread just acquired it right between our claim release and
            // disk read, treat as Live so we never steal our own process's lock!
            return OwnerLiveness::Live;
        }
        return OwnerLiveness::Dead;
    }

    match runtime.check_pid(existing.pid) {
        PidState::Dead => OwnerLiveness::Dead,
        PidState::Alive { start_time_ms } => {
            if start_time_ms == existing.start_time_ms {
                OwnerLiveness::Live
            } else {
                OwnerLiveness::Dead
            }
        }
        PidState::Unverifiable => OwnerLiveness::Unverifiable(format!(
            "cannot verify liveness of tool={} pid={}",
            existing.tool, existing.pid
        )),
    }
}

/// Race-safe dead-owner recovery: rename `<lock>` to a unique sibling name,
/// re-read to verify the claimed file still holds the exact stale record, then
/// unlink. If it changed concurrently (a live peer replaced it), restore
/// without clobbering and return `Ok(false)` so the caller backs off.
fn try_reclaim_dead_lock<R: LockRuntime>(
    lock_path: &Path,
    expected_record: &LockOwnerRecord,
    expected_bytes: &[u8],
    my_pid: u32,
    runtime: &R,
) -> Result<bool> {
    let parent = lock_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("lock path {} has no parent", lock_path.display()))?;
    let base = lock_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("lock path {} has invalid name", lock_path.display()))?;
    let claim_path = parent.join(format!("{base}.stale.{my_pid}.{}", new_uuid_v4()));

    runtime.on_before_steal_rename(lock_path);

    if let Err(e) = fs::rename(lock_path, &claim_path) {
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(e).with_context(|| {
            format!(
                "failed to claim stale lock {} -> {}",
                lock_path.display(),
                claim_path.display()
            )
        });
    }

    // Re-verify the exact claimed file before unlinking.
    let matches_stale = match inspect_lock_file(&claim_path) {
        Ok(LockInspection::Valid { record, raw_bytes }) => {
            record == *expected_record && raw_bytes == expected_bytes
        }
        _ => false,
    };

    if matches_stale {
        let _ = fs::remove_file(&claim_path);
        return Ok(true);
    }

    // We moved a newer (possibly live) lock! Restore without clobbering any
    // concurrent replacement at `lock_path`.
    restore_claimed_lock(&claim_path, lock_path);
    Ok(false)
}

fn restore_claimed_lock(claim_path: &Path, lock_path: &Path) {
    match fs::hard_link(claim_path, lock_path) {
        Ok(()) => {
            let _ = fs::remove_file(claim_path);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another writer already recreated `lock_path`; do not clobber it.
            let _ = fs::remove_file(claim_path);
        }
        Err(_) => {
            // Fallback only if `lock_path` is absent (e.g., FS without hard links).
            if fs::symlink_metadata(lock_path).is_err() {
                let _ = fs::rename(claim_path, lock_path);
            }
        }
    }
}

pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            bail!("refusing symlinked directory {}", dir.display());
        }
        if !meta.is_dir() {
            bail!("expected directory at {}, found non-dir", dir.display());
        }
        return Ok(());
    }
    fs::create_dir_all(dir)
        .with_context(|| format!("failed to create directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to chmod 0700 {}", dir.display()))?;
    }
    Ok(())
}

/// Generate a lowercase RFC 4122 UUID v4 string (`8-4-4-4-12` hex).
pub fn new_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

// ───────────────────────────────────────────────────────────────────────────
// OS primitives: bootId + startTimeMs (macOS sysctl, Linux /proc, Windows)
// ───────────────────────────────────────────────────────────────────────────

/// `kern.bootsessionuuid` is fixed for the whole boot. Unlike `kern.boottime`,
/// it does not move when the wall clock is stepped (NTP, manual time change),
/// so a live owner can never look like it belongs to an earlier boot.
#[cfg(target_os = "macos")]
fn os_boot_id() -> Result<String> {
    let name = c"kern.bootsessionuuid";
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        bail!(
            "sysctl(kern.bootsessionuuid) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let raw = &buf[..len.min(buf.len())];
    let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
    let id = std::str::from_utf8(&raw[..end])
        .context("kern.bootsessionuuid is not UTF-8")?
        .trim();
    if id.is_empty() {
        bail!("empty kern.bootsessionuuid");
    }
    Ok(id.to_string())
}

#[cfg(target_os = "linux")]
fn os_boot_id() -> Result<String> {
    let raw = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .context("failed to read /proc/sys/kernel/random/boot_id")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("empty /proc/sys/kernel/random/boot_id");
    }
    Ok(trimmed.to_string())
}

#[cfg(windows)]
fn os_boot_id() -> Result<String> {
    Ok("windows".to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn os_boot_id() -> Result<String> {
    Ok("unknown".to_string())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn os_self_start_time_ms() -> Result<u64> {
    match os_check_pid(std::process::id()) {
        PidState::Alive { start_time_ms } => Ok(start_time_ms),
        other => bail!(
            "could not determine current process startTimeMs (pid {}, state {:?})",
            std::process::id(),
            other
        ),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn os_self_start_time_ms() -> Result<u64> {
    // On Windows (and other non-macOS/Linux platforms), free locks are always
    // acquirable and stealing is disabled, so wall-clock epoch ms suffices.
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0))
}

#[cfg(target_os = "macos")]
fn os_check_pid(pid: u32) -> PidState {
    if pid == 0 {
        return PidState::Unverifiable;
    }
    let Ok(pid_i32) = libc::c_int::try_from(pid) else {
        return PidState::Dead;
    };

    // On macOS, `struct kinfo_proc` starts at offset 0 with
    // `struct extern_proc kp_proc`, whose first field at offset 0 is
    // `union { ...; struct timeval __p_starttime; } p_un`.
    #[repr(C)]
    struct KinfoProcPrefix {
        p_starttime: libc::timeval,
        _rest: [u8; 1024],
    }

    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        pid_i32,
    ];
    let mut buf = KinfoProcPrefix {
        p_starttime: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        _rest: [0u8; 1024],
    };
    let mut len = std::mem::size_of::<KinfoProcPrefix>();

    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            (&mut buf as *mut KinfoProcPrefix).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };

    if rc == 0 {
        if len >= std::mem::size_of::<libc::timeval>() {
            let tv = buf.p_starttime;
            if tv.tv_sec >= 0 && tv.tv_usec >= 0 {
                let start_time_ms = (tv.tv_sec as u64)
                    .saturating_mul(1000)
                    .saturating_add((tv.tv_usec as u64) / 1000);
                return PidState::Alive { start_time_ms };
            }
            return PidState::Unverifiable;
        }
        // `len == 0`: process not found in kernel proc table; confirm via kill(0).
        let krc = unsafe { libc::kill(pid_i32 as libc::pid_t, 0) };
        if krc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return PidState::Dead;
        }
        return PidState::Unverifiable;
    }

    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => PidState::Dead,
        _ => PidState::Unverifiable,
    }
}

#[cfg(target_os = "linux")]
fn os_check_pid(pid: u32) -> PidState {
    if pid == 0 {
        return PidState::Unverifiable;
    }
    let Ok(pid_t) = libc::pid_t::try_from(pid) else {
        return PidState::Dead;
    };
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            if let Some(close_idx) = stat.rfind(')') {
                let rest = stat[close_idx + 1..].trim();
                // Field 22 (starttime) is index 19 after field 2 (comm).
                if let Some(ticks_str) = rest.split_whitespace().nth(19) {
                    if let Ok(ticks) = ticks_str.parse::<u128>() {
                        let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
                        if clk_tck > 0 {
                            let start_time_ms = (ticks * 1000 / (clk_tck as u128)) as u64;
                            return PidState::Alive { start_time_ms };
                        }
                    }
                }
            }
            PidState::Unverifiable
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let krc = unsafe { libc::kill(pid_t, 0) };
            if krc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                PidState::Dead
            } else {
                PidState::Unverifiable
            }
        }
        Err(_) => PidState::Unverifiable,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn os_check_pid(_pid: u32) -> PidState {
    PidState::Unverifiable
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use tempfile::TempDir;

    type PathHookSlot = Mutex<Option<Box<dyn Fn(&Path) + Send + Sync>>>;

    struct FakeRuntime {
        boot_id: String,
        self_pid: u32,
        self_start_time_ms: u64,
        procs: Mutex<BTreeMap<u32, PidState>>,
        no_steal_platform: bool,
        clock_ms: AtomicU64,
        before_steal_hook: PathHookSlot,
        after_create_hook: PathHookSlot,
    }

    impl FakeRuntime {
        fn new(boot_id: &str, self_pid: u32, self_start_time_ms: u64) -> Self {
            let mut procs = BTreeMap::new();
            procs.insert(
                self_pid,
                PidState::Alive {
                    start_time_ms: self_start_time_ms,
                },
            );
            Self {
                boot_id: boot_id.to_string(),
                self_pid,
                self_start_time_ms,
                procs: Mutex::new(procs),
                no_steal_platform: false,
                clock_ms: AtomicU64::new(1_000),
                before_steal_hook: Mutex::new(None),
                after_create_hook: Mutex::new(None),
            }
        }

        fn set_proc(&self, pid: u32, state: PidState) {
            self.procs.lock().unwrap().insert(pid, state);
        }
    }

    impl LockRuntime for FakeRuntime {
        fn boot_id(&self) -> Result<String> {
            Ok(self.boot_id.clone())
        }

        fn self_pid(&self) -> u32 {
            self.self_pid
        }

        fn self_start_time_ms(&self) -> Result<u64> {
            Ok(self.self_start_time_ms)
        }

        fn check_pid(&self, pid: u32) -> PidState {
            self.procs
                .lock()
                .unwrap()
                .get(&pid)
                .copied()
                .unwrap_or(PidState::Dead)
        }

        fn is_no_steal_platform(&self) -> bool {
            self.no_steal_platform
        }

        fn now_ms(&self) -> u64 {
            self.clock_ms.load(Ordering::SeqCst)
        }

        fn sleep(&self, dur: Duration) {
            self.clock_ms
                .fetch_add(dur.as_millis().max(1) as u64, Ordering::SeqCst);
        }

        fn on_after_create_before_write(&self, lock_path: &Path) {
            if let Some(ref f) = *self.after_create_hook.lock().unwrap() {
                f(lock_path);
            }
        }

        fn on_before_steal_rename(&self, lock_path: &Path) {
            if let Some(ref f) = *self.before_steal_hook.lock().unwrap() {
                f(lock_path);
            }
        }
    }

    #[test]
    fn shared_lock_path_is_home_scoped_and_independent_of_makakoo_home() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("home/.claude/CLAUDE.md");
        let p1 = lock_path_for_target(&tmp.path().join("home"), None, &target);
        let p2 = lock_path_for_target(&tmp.path().join("home"), None, &target);
        assert_eq!(p1, p2);
        assert!(
            p1.to_string_lossy().contains("agent-config-locks"),
            "lock path must live under agent-config-locks: {}",
            p1.display()
        );
        let xdg = tmp.path().join("xdg-state");
        let p_xdg = lock_path_for_target(&tmp.path().join("home"), Some(&xdg), &target);
        assert!(p_xdg.starts_with(xdg.join("agent-config-locks")));
    }

    #[test]
    fn live_lock_is_never_stolen_and_times_out_with_fake_clock() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("live.lock");
        let owner_rt = FakeRuntime::new("boot-1", 4001, 10_000);
        let waiter_rt = FakeRuntime::new("boot-1", 4002, 20_000);
        waiter_rt.set_proc(
            4001,
            PidState::Alive {
                start_time_ms: 10_000,
            },
        );

        let guard = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_secs(1),
            Duration::from_millis(50),
            &owner_rt,
        )
        .unwrap();

        let err = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_millis(200),
            Duration::from_millis(50),
            &waiter_rt,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("timed out"), "unexpected error: {msg}");
        assert!(msg.contains(&lock_path.display().to_string()));
        assert!(lock_path.exists());
        drop(guard);
        assert!(!lock_path.exists());
    }

    #[test]
    fn dead_pid_different_boot_and_recycled_pid_are_recovered() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("stale.lock");
        let rt = FakeRuntime::new("boot-current", 5001, 50_000);

        // 1. Dead PID in same boot.
        let dead_rec = LockOwnerRecord {
            v: 1,
            tool: "makakoo".into(),
            pid: 9999,
            boot_id: "boot-current".into(),
            start_time_ms: 11_111,
        };
        fs::write(&lock_path, serde_json::to_vec(&dead_rec).unwrap()).unwrap();
        let g1 = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_millis(200),
            Duration::from_millis(20),
            &rt,
        )
        .expect("dead pid lock should be recovered");
        assert_eq!(g1.owner().pid, 5001);
        drop(g1);

        // 2. Different bootId (stale from before reboot, even if PID happens to be alive now!).
        rt.set_proc(
            7777,
            PidState::Alive {
                start_time_ms: 22_222,
            },
        );
        let old_boot = LockOwnerRecord {
            v: 1,
            tool: "desktop".into(),
            pid: 7777,
            boot_id: "boot-previous".into(),
            start_time_ms: 22_222,
        };
        fs::write(&lock_path, serde_json::to_vec(&old_boot).unwrap()).unwrap();
        let g2 = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_millis(200),
            Duration::from_millis(20),
            &rt,
        )
        .expect("previous-boot lock should be recovered");
        assert_eq!(g2.owner().pid, 5001);
        drop(g2);

        // 3. Recycled PID (alive in same boot, different startTimeMs).
        rt.set_proc(
            8888,
            PidState::Alive {
                start_time_ms: 99_999,
            },
        );
        let recycled = LockOwnerRecord {
            v: 1,
            tool: "makakoo".into(),
            pid: 8888,
            boot_id: "boot-current".into(),
            start_time_ms: 12_345,
        };
        fs::write(&lock_path, serde_json::to_vec(&recycled).unwrap()).unwrap();
        let g3 = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_millis(200),
            Duration::from_millis(20),
            &rt,
        )
        .expect("recycled pid lock should be recovered");
        assert_eq!(g3.owner().pid, 5001);
        drop(g3);
    }

    #[test]
    fn concurrent_reclaimer_race_restores_fresh_live_lock_instead_of_unlinking() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("race.lock");

        // Initial dead owner record on disk.
        let dead_rec = LockOwnerRecord {
            v: 1,
            tool: "makakoo".into(),
            pid: 6001,
            boot_id: "boot-1".into(),
            start_time_ms: 1_000,
        };
        fs::write(&lock_path, serde_json::to_vec(&dead_rec).unwrap()).unwrap();

        // Live replacement record that lands right before reclaimer's rename.
        let live_rec = LockOwnerRecord {
            v: 1,
            tool: "desktop".into(),
            pid: 6002,
            boot_id: "boot-1".into(),
            start_time_ms: 2_000,
        };
        let live_bytes = serde_json::to_vec(&live_rec).unwrap();

        let rt = FakeRuntime::new("boot-1", 6003, 3_000);
        rt.set_proc(
            6002,
            PidState::Alive {
                start_time_ms: 2_000,
            },
        );
        let swapped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapped_clone = Arc::clone(&swapped);
        let live_bytes_clone = live_bytes.clone();
        *rt.before_steal_hook.lock().unwrap() = Some(Box::new(move |lp: &Path| {
            if !swapped_clone.swap(true, Ordering::SeqCst) {
                fs::write(lp, &live_bytes_clone).unwrap();
            }
        }));

        // Reclaimer must detect the record changed after rename, restore the live lock,
        // back off, and time out without deleting the live lock.
        let err = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_millis(120),
            Duration::from_millis(40),
            &rt,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
        assert!(
            lock_path.exists(),
            "fresh live lock must be restored intact"
        );
        assert_eq!(
            fs::read(&lock_path).unwrap(),
            live_bytes,
            "live lock bytes must survive concurrent reclaimer race"
        );
    }

    #[test]
    fn windows_no_steal_acquires_free_lock_and_refuses_to_steal_occupied() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("win.lock");

        let mut rt = FakeRuntime::new("windows", 7001, 10_000);
        rt.no_steal_platform = true;

        // Free lock MUST be acquirable on Windows (Codex P1 #8).
        let guard = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_millis(100),
            Duration::from_millis(20),
            &rt,
        )
        .expect("Windows must acquire a free lock");
        assert!(lock_path.exists());
        drop(guard);
        assert!(!lock_path.exists());

        // Even a dead-looking record on disk must NEVER be stolen on Windows.
        let stale = LockOwnerRecord {
            v: 1,
            tool: "makakoo".into(),
            pid: 99_999,
            boot_id: "windows".into(),
            start_time_ms: 1,
        };
        fs::write(&lock_path, serde_json::to_vec(&stale).unwrap()).unwrap();
        let err = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_millis(100),
            Duration::from_millis(25),
            &rt,
        )
        .unwrap_err();
        assert!(err.to_string().contains("refusing to steal"));
        assert!(err.to_string().contains(&lock_path.display().to_string()));
        assert!(lock_path.exists(), "Windows must never steal existing lock");
    }

    #[test]
    fn unverifiable_corrupt_empty_and_foreign_records_wait_and_report_manual_remedy() {
        let tmp = TempDir::new().unwrap();
        let rt = FakeRuntime::new("boot-1", 8001, 10_000);

        for (name, payload) in [
            ("empty.lock", b"".as_slice()),
            ("corrupt.lock", b"{truncated".as_slice()),
            (
                "future-v.lock",
                br#"{"v":2,"tool":"desktop","pid":1,"bootId":"b","startTimeMs":1}"#,
            ),
            ("other-tool.lock", br#"{"owner":"legacy-tool","pid":123}"#),
        ] {
            let lp = tmp.path().join(name);
            fs::write(&lp, payload).unwrap();
            let err = ConfigFileLock::acquire_lock_file_with_runtime(
                &lp,
                Duration::from_millis(100),
                Duration::from_millis(25),
                &rt,
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("timed out"),
                "{name}: must wait until timeout, got: {msg}"
            );
            assert!(msg.contains("refusing to steal"), "{name}: {msg}");
            assert!(
                msg.contains(&lp.display().to_string()),
                "{name}: missing lock path in {msg}"
            );
            assert!(
                msg.contains("rm "),
                "{name}: missing manual remedy in {msg}"
            );
            assert_eq!(fs::read(&lp).unwrap(), payload, "{name}: must never steal");
        }
    }

    #[test]
    fn same_process_sibling_thread_cannot_steal_lock_even_mid_write() {
        let tmp = TempDir::new().unwrap();
        let lock_path = Arc::new(tmp.path().join("same-proc.lock"));
        let barrier_created = Arc::new(Barrier::new(2));
        let barrier_checked = Arc::new(Barrier::new(2));

        let lp1 = Arc::clone(&lock_path);
        let b1_created = Arc::clone(&barrier_created);
        let b1_checked = Arc::clone(&barrier_checked);

        let shared_pid = 9191u32;
        let t1 = std::thread::spawn(move || {
            let rt1 = FakeRuntime::new("boot-1", shared_pid, 55_000);
            *rt1.after_create_hook.lock().unwrap() = Some(Box::new(move |_p: &Path| {
                // Pause right after O_CREAT when file is 0 bytes!
                b1_created.wait();
                b1_checked.wait();
            }));
            let g = ConfigFileLock::acquire_lock_file_with_runtime(
                &lp1,
                Duration::from_millis(500),
                Duration::from_millis(10),
                &rt1,
            )
            .expect("thread 1 must acquire");
            // Keep lock alive briefly then release cleanly.
            drop(g);
        });

        // Wait until thread 1 has created the 0-byte lock file but not yet written JSON.
        barrier_created.wait();
        let rt2 = FakeRuntime::new("boot-1", shared_pid, 55_000);
        let err = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_millis(80),
            Duration::from_millis(20),
            &rt2,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("another thread in this process"),
            "sibling thread must see in-process lock, got: {err}"
        );
        barrier_checked.wait();
        t1.join().unwrap();
        assert!(!lock_path.exists());
    }

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn os_runtime_verifies_self_and_reclaims_real_dead_child_without_ps_or_hostname() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("os.lock");

        // Self acquisition via OsLockRuntime must succeed and record v1 fields.
        let g = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_secs(1),
            Duration::from_millis(10),
            &OsLockRuntime,
        )
        .unwrap();
        assert_eq!(g.owner().v, 1);
        assert_eq!(g.owner().tool, "makakoo");
        assert_eq!(g.owner().pid, std::process::id());
        assert!(!g.owner().boot_id.is_empty());
        assert!(g.owner().start_time_ms > 0);
        let boot_id = g.owner().boot_id.clone();
        drop(g);

        // Spawn and reap a child to get a real dead PID, then verify OsLockRuntime recovers it.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();

        let stale = LockOwnerRecord {
            v: 1,
            tool: "makakoo".into(),
            pid: dead_pid,
            boot_id,
            start_time_ms: 1,
        };
        fs::write(&lock_path, serde_json::to_vec(&stale).unwrap()).unwrap();

        let g2 = ConfigFileLock::acquire_lock_file_with_runtime(
            &lock_path,
            Duration::from_secs(1),
            Duration::from_millis(10),
            &OsLockRuntime,
        )
        .expect("OsLockRuntime must recover real dead PID");
        assert_eq!(g2.owner().pid, std::process::id());
        drop(g2);
        assert!(!lock_path.exists());
    }
}
