//! Safe filesystem operations, host path resolution, approved-root confinement,
//! and atomic mode-preserving writes for memory-only infect.
//!
//! Enforces CW-0.3 §3 refusal rules:
//! - Reject non-regular files (directories, FIFOs, sockets, device nodes)
//!   without ever blocking on open.
//! - Reject dangling symlinks and any leaf or parent symlink resolving outside
//!   the host's approved roots or into forbidden system paths.
//! - Preserve file permissions across atomic `create_new` temp + `fsync` +
//!   `chmod` + `rename` writes.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::infect::slots::{
    expand_tilde_against, resolve_opencode_config_path, SlotFormat, MEMORY_MARKDOWN_BLOCK_ID,
    MEMORY_OPENCODE_BLOCK_ID,
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Hermetic snapshot of environment inputs needed to resolve host config paths
/// and executable presence without touching process-global state in tests.
#[derive(Debug, Clone)]
pub struct PathEnv {
    pub home: PathBuf,
    pub makakoo_home: PathBuf,
    pub codex_home: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
    pub opencode_config: Option<PathBuf>,
    pub opencode_home: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub path_var: Option<OsString>,
}

impl PathEnv {
    /// Capture the current process environment.
    pub fn from_process_env() -> Result<Self> {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot resolve $HOME"))?;
        let makakoo_home = makakoo_core::platform::makakoo_home();
        Ok(Self {
            home,
            makakoo_home,
            codex_home: non_empty_env_path("CODEX_HOME"),
            claude_config_dir: non_empty_env_path("CLAUDE_CONFIG_DIR"),
            opencode_config: non_empty_env_path("OPENCODE_CONFIG"),
            opencode_home: non_empty_env_path("OPENCODE_HOME"),
            xdg_config_home: non_empty_env_path("XDG_CONFIG_HOME"),
            path_var: std::env::var_os("PATH"),
        })
    }

    /// Fully isolated environment for hermetic unit tests.
    #[cfg(test)]
    pub fn isolated(home: PathBuf, makakoo_home: PathBuf) -> Self {
        Self {
            home,
            makakoo_home,
            codex_home: None,
            claude_config_dir: None,
            opencode_config: None,
            opencode_home: None,
            xdg_config_home: None,
            path_var: None,
        }
    }
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Supported hosts for confined `--memory-only` operations (Spec 21 §4.1 / CW-4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MemoryHost {
    Codex,
    Claude,
    Gemini,
    OpenCode,
}

impl MemoryHost {
    pub const ALL: &'static [MemoryHost] = &[
        MemoryHost::Codex,
        MemoryHost::Claude,
        MemoryHost::Gemini,
        MemoryHost::OpenCode,
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "codex" => Some(MemoryHost::Codex),
            "claude" => Some(MemoryHost::Claude),
            "gemini" => Some(MemoryHost::Gemini),
            "opencode" => Some(MemoryHost::OpenCode),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            MemoryHost::Codex => "codex",
            MemoryHost::Claude => "claude",
            MemoryHost::Gemini => "gemini",
            MemoryHost::OpenCode => "opencode",
        }
    }

    pub fn binary_name(&self) -> &'static str {
        self.as_str()
    }

    pub fn format(&self) -> SlotFormat {
        match self {
            MemoryHost::OpenCode => SlotFormat::OpencodeJson,
            MemoryHost::Codex | MemoryHost::Claude | MemoryHost::Gemini => SlotFormat::Markdown,
        }
    }

    pub fn block_id(&self) -> &'static str {
        match self {
            MemoryHost::OpenCode => MEMORY_OPENCODE_BLOCK_ID,
            MemoryHost::Codex | MemoryHost::Claude | MemoryHost::Gemini => MEMORY_MARKDOWN_BLOCK_ID,
        }
    }

    /// Default file mode when creating a brand-new slot file (CW-0.3 §3).
    pub fn default_new_file_mode(&self) -> u32 {
        match self {
            MemoryHost::OpenCode => 0o600,
            MemoryHost::Codex | MemoryHost::Claude | MemoryHost::Gemini => 0o644,
        }
    }

    /// Resolve the host's memory slot path under `env`.
    pub fn resolve_slot_path(&self, env: &PathEnv) -> PathBuf {
        match self {
            MemoryHost::Codex => env.home.join("AGENTS.md"),
            MemoryHost::Claude => {
                let dir = env
                    .claude_config_dir
                    .as_deref()
                    .map(|p| expand_tilde_against(p, &env.home))
                    .unwrap_or_else(|| env.home.join(".claude"));
                dir.join("CLAUDE.md")
            }
            MemoryHost::Gemini => env.home.join(".gemini").join("GEMINI.md"),
            MemoryHost::OpenCode => resolve_opencode_config_path(
                &env.home,
                env.opencode_config.as_deref(),
                env.opencode_home.as_deref(),
                env.xdg_config_home.as_deref(),
            ),
        }
    }

    /// Determine whether this host is present on the machine (either its
    /// config surface/target exists on disk or its executable is on `PATH`).
    ///
    /// Uses `symlink_metadata` for filesystem checks so a broken symlink or
    /// FIFO placed at the target path is NOT silently ignored as absent — it
    /// proceeds into target validation and fails closed with an explicit
    /// refusal.
    pub fn is_present(&self, env: &PathEnv) -> bool {
        let slot_path = self.resolve_slot_path(env);
        if fs::symlink_metadata(&slot_path).is_ok() {
            return true;
        }
        let config_dir_present = match self {
            MemoryHost::Codex => {
                let codex_dir = env
                    .codex_home
                    .as_deref()
                    .map(|p| expand_tilde_against(p, &env.home))
                    .unwrap_or_else(|| env.home.join(".codex"));
                fs::symlink_metadata(&codex_dir).is_ok()
            }
            MemoryHost::Claude => {
                let claude_dir = env
                    .claude_config_dir
                    .as_deref()
                    .map(|p| expand_tilde_against(p, &env.home))
                    .unwrap_or_else(|| env.home.join(".claude"));
                fs::symlink_metadata(&claude_dir).is_ok()
            }
            MemoryHost::Gemini => fs::symlink_metadata(env.home.join(".gemini")).is_ok(),
            MemoryHost::OpenCode => {
                if env
                    .opencode_config
                    .as_deref()
                    .is_some_and(|p| !p.as_os_str().is_empty())
                {
                    // Explicit OPENCODE_CONFIG points directly at a file (already
                    // checked above); its parent may be a shared dir like /tmp.
                    false
                } else if let Some(oc_home) = env
                    .opencode_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    fs::symlink_metadata(expand_tilde_against(oc_home, &env.home)).is_ok()
                } else if let Some(xdg) = env
                    .xdg_config_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
                {
                    fs::symlink_metadata(xdg.join("opencode")).is_ok()
                } else {
                    fs::symlink_metadata(env.home.join(".config").join("opencode")).is_ok()
                }
            }
        };
        if config_dir_present {
            return true;
        }
        find_executable_in_path(self.binary_name(), env.path_var.as_deref()).is_some()
    }

    /// Compute the approved real-path roots for this host (CW-0.3 §3).
    ///
    /// Notice we canonicalize `$HOME` (or the explicit env override anchor),
    /// NOT the host's default dotdir, so a symlinked `~/.claude -> /tmp/evil`
    /// resolves outside `<real_home>/.claude` and is refused.
    pub fn approved_roots(&self, env: &PathEnv) -> Result<Vec<PathBuf>> {
        let real_home = canonicalize_existing_prefix(&env.home)
            .with_context(|| format!("cannot resolve $HOME {}", env.home.display()))?;

        let mut roots = Vec::new();
        match self {
            MemoryHost::Codex => {
                roots.push(real_home);
                if let Some(ch) = env
                    .codex_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    let expanded = expand_tilde_against(ch, &env.home);
                    roots.push(canonicalize_existing_prefix(&expanded)?);
                }
            }
            MemoryHost::Claude => {
                if let Some(cd) = env
                    .claude_config_dir
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    let expanded = expand_tilde_against(cd, &env.home);
                    roots.push(canonicalize_existing_prefix(&expanded)?);
                } else {
                    roots.push(real_home.join(".claude"));
                }
            }
            MemoryHost::Gemini => {
                roots.push(real_home.join(".gemini"));
            }
            MemoryHost::OpenCode => {
                if let Some(cfg) = env
                    .opencode_config
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    let expanded = expand_tilde_against(cfg, &env.home);
                    let parent = expanded.parent().ok_or_else(|| {
                        anyhow!(
                            "OPENCODE_CONFIG {} has no parent directory",
                            expanded.display()
                        )
                    })?;
                    roots.push(canonicalize_existing_prefix(parent)?);
                } else if let Some(oc_home) = env
                    .opencode_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    let expanded = expand_tilde_against(oc_home, &env.home);
                    roots.push(canonicalize_existing_prefix(&expanded)?);
                } else if let Some(xdg) = env
                    .xdg_config_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
                {
                    let real_xdg = canonicalize_existing_prefix(xdg)?;
                    roots.push(real_xdg.join("opencode"));
                } else {
                    roots.push(real_home.join(".config").join("opencode"));
                }
            }
        }
        Ok(roots)
    }
}

/// Result of resolving and validating a target file path against approved roots.
#[derive(Debug, Clone)]
pub enum SafeTarget {
    Existing { real_path: PathBuf, mode: u32 },
    Missing { real_path: PathBuf },
}

impl SafeTarget {
    pub fn real_path(&self) -> &Path {
        match self {
            SafeTarget::Existing { real_path, .. } | SafeTarget::Missing { real_path } => real_path,
        }
    }
}

/// Resolve all parent and leaf symlinks on `target` and verify it is either a
/// regular file or an absent path strictly inside `approved_roots` (and never
/// inside a forbidden system directory).
///
/// Fails closed on:
/// - FIFOs, sockets, directories, device nodes (checked without blocking open)
/// - Dangling symlinks (at leaf or any ancestor)
/// - Symlinks pointing outside `approved_roots` or into forbidden system roots
/// - Unreadable paths (`EACCES` / `EPERM`)
pub fn resolve_safe_target(target: &Path, approved_roots: &[PathBuf]) -> Result<SafeTarget> {
    if !target.is_absolute() {
        bail!("refusing relative target path {}", target.display());
    }
    if target
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!("refusing path with parent traversal {}", target.display());
    }

    match fs::symlink_metadata(target) {
        Ok(lmeta) => {
            if lmeta.file_type().is_symlink() {
                let real = fs::canonicalize(target).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        anyhow!("refusing dangling symlink {}", target.display())
                    } else {
                        anyhow!("cannot resolve symlink {}: {e}", target.display())
                    }
                })?;
                let meta = fs::metadata(&real)
                    .with_context(|| format!("cannot stat symlink target {}", real.display()))?;
                if !meta.file_type().is_file() {
                    bail!(
                        "refusing non-regular file {} (resolved from {})",
                        real.display(),
                        target.display()
                    );
                }
                ensure_within_approved_roots(&real, approved_roots)?;
                return Ok(SafeTarget::Existing {
                    real_path: real,
                    mode: file_mode(&meta),
                });
            }

            if !lmeta.file_type().is_file() {
                bail!("refusing non-regular file {}", target.display());
            }

            let real = fs::canonicalize(target)
                .with_context(|| format!("cannot resolve path {}", target.display()))?;
            let meta = fs::metadata(&real)
                .with_context(|| format!("cannot stat resolved path {}", real.display()))?;
            if !meta.file_type().is_file() {
                bail!("refusing non-regular file {}", real.display());
            }
            ensure_within_approved_roots(&real, approved_roots)?;
            Ok(SafeTarget::Existing {
                real_path: real,
                mode: file_mode(&meta),
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let real = resolve_missing_target_real_path(target)?;
            ensure_within_approved_roots(&real, approved_roots)?;
            Ok(SafeTarget::Missing { real_path: real })
        }
        Err(e) => bail!("cannot inspect target {}: {e}", target.display()),
    }
}

/// Resolve the real path of a not-yet-existing file by checking every existing
/// ancestor (rejecting dangling symlinks or non-directory ancestors) and
/// joining the remaining path segments onto the canonicalized deepest existing
/// ancestor.
fn resolve_missing_target_real_path(target: &Path) -> Result<PathBuf> {
    let mut missing_tail: Vec<OsString> = Vec::new();
    let mut cur = target;
    loop {
        match fs::symlink_metadata(cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let real = fs::canonicalize(cur).map_err(|e| {
                        if e.kind() == std::io::ErrorKind::NotFound {
                            anyhow!("refusing dangling symlink ancestor {}", cur.display())
                        } else {
                            anyhow!("cannot resolve ancestor symlink {}: {e}", cur.display())
                        }
                    })?;
                    let target_meta = fs::metadata(&real).with_context(|| {
                        format!("cannot stat ancestor target {}", real.display())
                    })?;
                    if !target_meta.is_dir() {
                        bail!("refusing non-directory ancestor {}", real.display());
                    }
                    let mut out = real;
                    for seg in missing_tail.into_iter().rev() {
                        out.push(seg);
                    }
                    return Ok(out);
                }
                if !meta.is_dir() {
                    bail!("refusing non-directory ancestor {}", cur.display());
                }
                let mut out = fs::canonicalize(cur)
                    .with_context(|| format!("cannot canonicalize ancestor {}", cur.display()))?;
                for seg in missing_tail.into_iter().rev() {
                    out.push(seg);
                }
                return Ok(out);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let name = cur.file_name().ok_or_else(|| {
                    anyhow!("path {} has no existing ancestor", target.display())
                })?;
                missing_tail.push(name.to_os_string());
                cur = cur.parent().ok_or_else(|| {
                    anyhow!("path {} has no existing ancestor", target.display())
                })?;
            }
            Err(e) => bail!("cannot inspect ancestor {}: {e}", cur.display()),
        }
    }
}

/// Canonicalize `path` if it exists, or its deepest existing ancestor joined
/// with the remaining non-existent segments.
pub fn canonicalize_existing_prefix(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("expected absolute path, got {}", path.display());
    }
    match fs::canonicalize(path) {
        Ok(real) => Ok(real),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            resolve_missing_target_real_path(path)
        }
        Err(e) => bail!("cannot resolve {}: {e}", path.display()),
    }
}

fn ensure_within_approved_roots(real_target: &Path, approved_roots: &[PathBuf]) -> Result<()> {
    if is_forbidden_system_path(real_target) {
        bail!(
            "refusing symlink/path into forbidden system location {}",
            real_target.display()
        );
    }
    let allowed = approved_roots.iter().any(|root| {
        !is_forbidden_system_path(root) && real_target.starts_with(root) && real_target != root
    });
    if !allowed {
        let roots_desc: Vec<String> = approved_roots
            .iter()
            .map(|r| r.display().to_string())
            .collect();
        bail!(
            "refusing path {} outside approved roots [{}]",
            real_target.display(),
            roots_desc.join(", ")
        );
    }
    Ok(())
}

fn is_forbidden_system_path(path: &Path) -> bool {
    const FORBIDDEN: &[&str] = &[
        "/etc",
        "/private/etc",
        "/System",
        "/usr",
        "/bin",
        "/sbin",
        "/dev",
        "/proc",
        "/sys",
    ];
    FORBIDDEN.iter().any(|prefix| path.starts_with(prefix))
}

/// Read a regular file at `real_path` safely without following symlinks or
/// blocking on a FIFO.
pub fn read_regular_file_bytes(real_path: &Path) -> Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts
        .open(real_path)
        .with_context(|| format!("failed to open {}", real_path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("failed to fstat {}", real_path.display()))?;
    if !meta.file_type().is_file() {
        bail!("refusing non-regular file {}", real_path.display());
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .with_context(|| format!("failed to read {}", real_path.display()))?;
    Ok(buf)
}

/// Ensure a directory exists with owner-only (`0700`) permissions on Unix,
/// refusing if the directory itself is a symlink.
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

/// Generate a unique sibling temporary path next to `target`.
pub fn next_sibling_tmp_path(target: &Path, tag: &str) -> Result<PathBuf> {
    let parent = target
        .parent()
        .ok_or_else(|| anyhow!("target {} has no parent directory", target.display()))?;
    let count = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok(parent.join(format!(
        ".makakoo.{tag}.{}.{}.{}.tmp",
        std::process::id(),
        count,
        nanos
    )))
}

/// Write `bytes` to `tmp_path` using `create_new` (`O_EXCL | O_NOFOLLOW`),
/// `fsync`, and explicit `chmod` to `mode`. Does NOT rename yet so the caller
/// can record a `pendingOp` before the atomic rename.
pub fn stage_atomic_temp_file(tmp_path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    if let Some(parent) = tmp_path.parent() {
        if let Ok(meta) = fs::symlink_metadata(parent) {
            if meta.file_type().is_symlink() {
                bail!("refusing symlinked parent directory {}", parent.display());
            }
            if !meta.is_dir() {
                bail!("parent {} is not a directory", parent.display());
            }
        } else {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create parent dir {}", parent.display()))?;
        }
    }

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts
        .open(tmp_path)
        .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;

    let write_res: Result<()> = (|| {
        file.write_all(bytes)
            .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to fsync temp file {}", tmp_path.display()))?;
        #[cfg(unix)]
        {
            file.set_permissions(fs::Permissions::from_mode(mode & 0o777))
                .with_context(|| {
                    format!(
                        "failed to set mode {:o} on temp file {}",
                        mode & 0o777,
                        tmp_path.display()
                    )
                })?;
        }
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(tmp_path);
        return Err(e);
    }
    Ok(())
}

/// Complete a staged atomic write by renaming `tmp_path` onto `real_path` and
/// refusing if `real_path` became a symlink or non-regular file.
pub fn commit_atomic_rename(tmp_path: &Path, real_path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(real_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            let _ = fs::remove_file(tmp_path);
            bail!(
                "refusing atomic replace onto symlink or non-regular file {}",
                real_path.display()
            );
        }
    }
    if let Err(e) = fs::rename(tmp_path, real_path) {
        let _ = fs::remove_file(tmp_path);
        return Err(e).with_context(|| {
            format!(
                "failed to rename {} -> {}",
                tmp_path.display(),
                real_path.display()
            )
        });
    }
    sync_parent_dir(real_path);
    Ok(())
}

/// Convenience one-step atomic write (used for state files).
pub fn atomic_write_bytes(real_path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let tmp = next_sibling_tmp_path(real_path, "state")?;
    stage_atomic_temp_file(&tmp, bytes, mode)?;
    commit_atomic_rename(&tmp, real_path)
}

fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn file_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o644
    }
}

fn find_executable_in_path(binary: &str, path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        for ext in &["exe", "cmd", "bat"] {
            let with_ext = candidate.with_extension(ext);
            if is_executable_file(&with_ext) {
                return Some(with_ext);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}
