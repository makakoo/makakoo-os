//! Safe filesystem operations, host path resolution, per-host approved-root
//! confinement, validated sibling temp files, and pre-commit verified atomic
//! writes for memory-only infect.
//!
//! Enforces CW-0.3 §3 and CW-4.1 triage rules:
//! - Reject non-regular files (directories, FIFOs, sockets, device nodes)
//!   without ever blocking on open (`O_NOFOLLOW | O_NONBLOCK` + `fstat`).
//! - Reject dangling symlinks and any leaf or parent symlink resolving outside
//!   the host's own approved roots / canonical slot path, into another host's
//!   roots, or into forbidden system paths. `$HOME` as a whole is never a root.
//! - Count a host present only if its CLI binary resolves locally OR its slot
//!   directory is a real directory (not a regular file, not a dangling link).
//! - Immediately before rename/unlink under the lock, re-resolve the target and
//!   require `real_path == locked_path`, matching pre-write SHA-256, and matching
//!   `(dev, ino)` identity; otherwise abort with no write.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::infect::config_lock::new_uuid_v4;
use crate::infect::slots::{
    expand_tilde_against, resolve_opencode_config_path, SlotFormat, MEMORY_MARKDOWN_BLOCK_ID,
    MEMORY_OPENCODE_BLOCK_ID,
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

/// Hermetic snapshot of environment inputs needed to resolve host config paths,
/// HOME-scoped state/locks, and executable presence without reading global env
/// vars in tests.
#[derive(Debug, Clone)]
pub struct PathEnv {
    pub home: PathBuf,
    pub makakoo_home: PathBuf,
    pub xdg_state_home: Option<PathBuf>,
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
            xdg_state_home: non_empty_env_path("XDG_STATE_HOME"),
            codex_home: non_empty_env_path("CODEX_HOME"),
            claude_config_dir: non_empty_env_path("CLAUDE_CONFIG_DIR"),
            opencode_config: non_empty_env_path("OPENCODE_CONFIG"),
            opencode_home: non_empty_env_path("OPENCODE_HOME"),
            xdg_config_home: non_empty_env_path("XDG_CONFIG_HOME"),
            path_var: std::env::var_os("PATH"),
        })
    }

    /// Build a `PathEnv` anchored at an explicit `home` and `makakoo_home`,
    /// reading override env vars only when `home` matches process `$HOME`.
    pub fn for_home(home: PathBuf, makakoo_home: PathBuf) -> Self {
        let same_home = dirs::home_dir().as_deref() == Some(home.as_path());
        if same_home {
            Self {
                home,
                makakoo_home,
                xdg_state_home: non_empty_env_path("XDG_STATE_HOME"),
                codex_home: non_empty_env_path("CODEX_HOME"),
                claude_config_dir: non_empty_env_path("CLAUDE_CONFIG_DIR"),
                opencode_config: non_empty_env_path("OPENCODE_CONFIG"),
                opencode_home: non_empty_env_path("OPENCODE_HOME"),
                xdg_config_home: non_empty_env_path("XDG_CONFIG_HOME"),
                path_var: std::env::var_os("PATH"),
            }
        } else {
            Self {
                home,
                makakoo_home,
                xdg_state_home: None,
                codex_home: None,
                claude_config_dir: None,
                opencode_config: None,
                opencode_home: None,
                xdg_config_home: None,
                path_var: None,
            }
        }
    }

    /// Fully isolated environment for hermetic unit tests.
    #[cfg(test)]
    pub fn isolated(home: PathBuf, makakoo_home: PathBuf) -> Self {
        Self {
            home,
            makakoo_home,
            xdg_state_home: None,
            codex_home: None,
            claude_config_dir: None,
            opencode_config: None,
            opencode_home: None,
            xdg_config_home: None,
            path_var: None,
        }
    }

    pub fn xdg_state_home(&self) -> Option<&Path> {
        self.xdg_state_home.as_deref()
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

/// Stable slot serialization format reported by `--memory-only --verify --json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerifySlotFormat {
    Markdown,
    OpencodeJson,
}

/// Per-host confinement scope: approved directories, approved exact canonical
/// slot files, and forbidden roots belonging to other hosts.
#[derive(Debug, Clone)]
pub struct ApprovedScope {
    pub dirs: Vec<PathBuf>,
    pub exact_files: Vec<PathBuf>,
    pub other_host_dirs: Vec<PathBuf>,
    pub other_host_files: Vec<PathBuf>,
}

impl ApprovedScope {
    pub fn check(&self, real_target: &Path) -> Result<()> {
        if is_forbidden_system_path(real_target) {
            bail!(
                "refusing symlink/path into forbidden system location {}",
                real_target.display()
            );
        }
        if self
            .other_host_dirs
            .iter()
            .any(|d| real_target.starts_with(d))
            || self.other_host_files.iter().any(|f| real_target == f)
        {
            bail!(
                "refusing path {} resolving into another host's approved roots",
                real_target.display()
            );
        }
        let in_exact = self.exact_files.iter().any(|f| real_target == f);
        let in_dir = self.dirs.iter().any(|root| {
            !is_forbidden_system_path(root) && real_target.starts_with(root) && real_target != root
        });
        if !in_exact && !in_dir {
            let mut roots_desc: Vec<String> = self
                .dirs
                .iter()
                .chain(self.exact_files.iter())
                .map(|r| r.display().to_string())
                .collect();
            roots_desc.sort();
            roots_desc.dedup();
            bail!(
                "refusing path {} outside approved roots [{}]",
                real_target.display(),
                roots_desc.join(", ")
            );
        }
        Ok(())
    }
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

    pub fn verify_format(&self) -> VerifySlotFormat {
        match self {
            MemoryHost::OpenCode => VerifySlotFormat::OpencodeJson,
            MemoryHost::Codex | MemoryHost::Claude | MemoryHost::Gemini => {
                VerifySlotFormat::Markdown
            }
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

    /// Whether this host is supported for memory-only `infect` / `repair` in v1
    /// (Decision D15: Codex memory is out of v1 because `$HOME/AGENTS.md` is not
    /// loaded by stock Codex inside repositories).
    pub fn is_supported_v1(&self) -> bool {
        !matches!(self, MemoryHost::Codex)
    }

    /// Default slot path under `$HOME` without env overrides.
    pub fn default_slot_path(&self, env: &PathEnv) -> PathBuf {
        match self {
            MemoryHost::Codex => env.home.join("AGENTS.md"),
            MemoryHost::Claude => env.home.join(".claude").join("CLAUDE.md"),
            MemoryHost::Gemini => env.home.join(".gemini").join("GEMINI.md"),
            MemoryHost::OpenCode => env
                .home
                .join(".config")
                .join("opencode")
                .join("opencode.json"),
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
                    .filter(|p| !p.as_os_str().is_empty())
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

    /// Resolve Codex's `config.toml` path (used for read-only residual wiring checks).
    pub fn codex_config_toml_path(env: &PathEnv) -> PathBuf {
        let dir = env
            .codex_home
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| expand_tilde_against(p, &env.home))
            .unwrap_or_else(|| env.home.join(".codex"));
        dir.join("config.toml")
    }

    /// Determine whether this host is present on the machine.
    ///
    /// A host counts as present only if:
    /// - its CLI binary resolves locally on `PATH`, OR
    /// - its slot directory is a real directory (not a regular file, not a
    ///   dangling symlink).
    ///
    /// Note: For Claude/Gemini/OpenCode whose slot lives inside the slot
    /// directory, a non-dangling symlink pointing to an existing directory
    /// is also handed to [`resolve_safe_target`] so symlink escapes fail closed
    /// with an explicit refusal rather than being silently ignored. For Codex,
    /// whose slot is `~/AGENTS.md` (outside `~/.codex`), `~/.codex` must be a
    /// real directory (`!is_symlink && is_dir`).
    pub fn is_present(&self, env: &PathEnv) -> bool {
        if find_executable_in_path(self.binary_name(), env.path_var.as_deref()).is_some() {
            return true;
        }
        match self {
            MemoryHost::Codex => {
                let codex_dir = env
                    .codex_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| expand_tilde_against(p, &env.home))
                    .unwrap_or_else(|| env.home.join(".codex"));
                fs::symlink_metadata(&codex_dir)
                    .map(|m| m.file_type().is_dir())
                    .unwrap_or(false)
            }
            MemoryHost::Claude => {
                let claude_dir = env
                    .claude_config_dir
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| expand_tilde_against(p, &env.home))
                    .unwrap_or_else(|| env.home.join(".claude"));
                is_dir_or_live_dir_symlink(&claude_dir)
            }
            MemoryHost::Gemini => is_dir_or_live_dir_symlink(&env.home.join(".gemini")),
            MemoryHost::OpenCode => {
                if env
                    .opencode_config
                    .as_deref()
                    .is_some_and(|p| !p.as_os_str().is_empty())
                {
                    let slot_path = self.resolve_slot_path(env);
                    // Explicit OPENCODE_CONFIG points directly at a file: count
                    // present only if that slot entry exists (including FIFO or
                    // symlink so target validation fails closed on bad types).
                    fs::symlink_metadata(&slot_path).is_ok()
                } else if let Some(oc_home) = env
                    .opencode_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    is_dir_or_live_dir_symlink(&expand_tilde_against(oc_home, &env.home))
                } else if let Some(xdg) = env
                    .xdg_config_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
                {
                    is_dir_or_live_dir_symlink(&xdg.join("opencode"))
                } else {
                    is_dir_or_live_dir_symlink(&env.home.join(".config").join("opencode"))
                }
            }
        }
    }

    /// Compute the host's own `(approved_dirs, approved_exact_files)` without
    /// ever granting `$HOME` as a whole directory root.
    fn own_roots_and_files(
        &self,
        env: &PathEnv,
        real_home: &Path,
    ) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
        let mut dirs = Vec::new();
        let mut exact_files = Vec::new();
        match self {
            MemoryHost::Codex => {
                // Codex approved roots: `$CODEX_HOME` or `~/.codex`, PLUS the
                // exact home `~/AGENTS.md` slot file. `$HOME` is NOT a root.
                if let Some(ch) = env
                    .codex_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    let expanded = expand_tilde_against(ch, &env.home);
                    let canon = canonicalize_existing_prefix(&expanded)?;
                    if real_home.starts_with(&canon) {
                        bail!(
                            "refusing CODEX_HOME {} equal to or enclosing $HOME",
                            canon.display()
                        );
                    }
                    dirs.push(canon);
                } else {
                    dirs.push(real_home.join(".codex"));
                }
                exact_files.push(real_home.join("AGENTS.md"));
            }
            MemoryHost::Claude => {
                if let Some(cd) = env
                    .claude_config_dir
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    let expanded = expand_tilde_against(cd, &env.home);
                    let canon = canonicalize_existing_prefix(&expanded)?;
                    if real_home.starts_with(&canon) {
                        bail!(
                            "refusing CLAUDE_CONFIG_DIR {} equal to or enclosing $HOME",
                            canon.display()
                        );
                    }
                    dirs.push(canon);
                } else {
                    dirs.push(real_home.join(".claude"));
                }
            }
            MemoryHost::Gemini => {
                dirs.push(real_home.join(".gemini"));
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
                    let file_name = expanded.file_name().ok_or_else(|| {
                        anyhow!("OPENCODE_CONFIG {} has no file name", expanded.display())
                    })?;
                    let real_parent = canonicalize_existing_prefix(parent)?;
                    exact_files.push(real_parent.join(file_name));
                    // Never promote `$HOME` itself (or an ancestor) into an OpenCode directory root.
                    if !real_home.starts_with(&real_parent) {
                        dirs.push(real_parent);
                    }
                } else if let Some(oc_home) = env
                    .opencode_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    let expanded = expand_tilde_against(oc_home, &env.home);
                    let canon = canonicalize_existing_prefix(&expanded)?;
                    if real_home.starts_with(&canon) {
                        bail!(
                            "refusing OPENCODE_HOME {} equal to or enclosing $HOME",
                            canon.display()
                        );
                    }
                    dirs.push(canon);
                } else if let Some(xdg) = env
                    .xdg_config_home
                    .as_deref()
                    .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
                {
                    let real_xdg = canonicalize_existing_prefix(xdg)?;
                    dirs.push(real_xdg.join("opencode"));
                } else {
                    dirs.push(real_home.join(".config").join("opencode"));
                }
            }
        }
        Ok((dirs, exact_files))
    }

    /// Compute the full confinement scope for this host, including exclusion
    /// of every other host's roots and canonical slot paths.
    pub fn approved_scope(&self, env: &PathEnv) -> Result<ApprovedScope> {
        let real_home = canonicalize_existing_prefix(&env.home)
            .with_context(|| format!("cannot resolve $HOME {}", env.home.display()))?;
        let (dirs, exact_files) = self.own_roots_and_files(env, &real_home)?;

        let mut other_host_dirs = Vec::new();
        let mut other_host_files = Vec::new();
        for &other in MemoryHost::ALL {
            if other == *self {
                continue;
            }
            // Always exclude other hosts' canonical default roots.
            match other {
                MemoryHost::Codex => {
                    other_host_dirs.push(real_home.join(".codex"));
                    other_host_files.push(real_home.join("AGENTS.md"));
                }
                MemoryHost::Claude => {
                    other_host_dirs.push(real_home.join(".claude"));
                }
                MemoryHost::Gemini => {
                    other_host_dirs.push(real_home.join(".gemini"));
                }
                MemoryHost::OpenCode => {
                    other_host_dirs.push(real_home.join(".config").join("opencode"));
                }
            }
            // Also exclude env-overridden roots for other hosts when resolvable.
            if let Ok((o_dirs, o_files)) = other.own_roots_and_files(env, &real_home) {
                other_host_dirs.extend(o_dirs);
                other_host_files.extend(o_files);
            }
            // Triage #5 (Codex P1-5): exclude the *resolved* destination of every
            // other supported host's slot (not only its spelling), so a symlink
            // like `~/AGENTS.md -> ~/.claude/CLAUDE.md` is refused as a shared
            // destination even from the target host's side.
            for candidate in [other.resolve_slot_path(env), other.default_slot_path(env)] {
                if let Ok(resolved) = fs::canonicalize(&candidate) {
                    if !other_host_files.contains(&resolved) {
                        other_host_files.push(resolved);
                    }
                } else if let Ok(resolved) = canonicalize_existing_prefix(&candidate) {
                    if !other_host_files.contains(&resolved) {
                        other_host_files.push(resolved);
                    }
                }
            }
        }

        Ok(ApprovedScope {
            dirs,
            exact_files,
            other_host_dirs,
            other_host_files,
        })
    }

    /// Confinement scope for disconnecting a previously recorded ledger
    /// destination `recorded_real_path` even when the env override that created
    /// it (e.g. `CLAUDE_CONFIG_DIR=A`) is no longer set (Triage #4).
    ///
    /// Still rejects forbidden system locations and any path resolving inside
    /// another host's approved roots or resolved slots.
    pub fn scope_for_recorded_destination(
        &self,
        env: &PathEnv,
        recorded_real_path: &Path,
    ) -> Result<ApprovedScope> {
        if !recorded_real_path.is_absolute() {
            bail!(
                "refusing relative recorded destination {}",
                recorded_real_path.display()
            );
        }
        if recorded_real_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            bail!(
                "refusing recorded destination with parent traversal {}",
                recorded_real_path.display()
            );
        }
        let real_home = canonicalize_existing_prefix(&env.home)
            .with_context(|| format!("cannot resolve $HOME {}", env.home.display()))?;
        let mut other_host_dirs = Vec::new();
        let mut other_host_files = Vec::new();
        for &other in MemoryHost::ALL {
            if other == *self {
                continue;
            }
            match other {
                MemoryHost::Codex => {
                    other_host_dirs.push(real_home.join(".codex"));
                    other_host_files.push(real_home.join("AGENTS.md"));
                }
                MemoryHost::Claude => other_host_dirs.push(real_home.join(".claude")),
                MemoryHost::Gemini => other_host_dirs.push(real_home.join(".gemini")),
                MemoryHost::OpenCode => {
                    other_host_dirs.push(real_home.join(".config").join("opencode"))
                }
            }
            if let Ok((o_dirs, o_files)) = other.own_roots_and_files(env, &real_home) {
                other_host_dirs.extend(o_dirs);
                other_host_files.extend(o_files);
            }
        }
        Ok(ApprovedScope {
            dirs: Vec::new(),
            exact_files: vec![recorded_real_path.to_path_buf()],
            other_host_dirs,
            other_host_files,
        })
    }

    /// Confinement scope for the persona-free generated OpenCode instruction
    /// file at `$MAKAKOO_HOME/bootstrap/memory-instructions.md`.
    pub fn scope_for_memory_instructions_file(
        env: &PathEnv,
        makakoo_home: &Path,
    ) -> Result<ApprovedScope> {
        let real_mh = canonicalize_existing_prefix(makakoo_home)
            .with_context(|| format!("cannot resolve MAKAKOO_HOME {}", makakoo_home.display()))?;
        let bootstrap_dir = canonicalize_existing_prefix(&real_mh.join("bootstrap"))?;
        if !bootstrap_dir.starts_with(&real_mh) {
            bail!(
                "refusing bootstrap directory {} escaping MAKAKOO_HOME {}",
                bootstrap_dir.display(),
                real_mh.display()
            );
        }
        let exact_file = bootstrap_dir.join("memory-instructions.md");
        let real_home = canonicalize_existing_prefix(&env.home)
            .with_context(|| format!("cannot resolve $HOME {}", env.home.display()))?;
        let mut other_host_dirs = Vec::new();
        let mut other_host_files = Vec::new();
        for &h in MemoryHost::ALL {
            match h {
                MemoryHost::Codex => {
                    other_host_dirs.push(real_home.join(".codex"));
                    other_host_files.push(real_home.join("AGENTS.md"));
                }
                MemoryHost::Claude => other_host_dirs.push(real_home.join(".claude")),
                MemoryHost::Gemini => other_host_dirs.push(real_home.join(".gemini")),
                MemoryHost::OpenCode => {
                    other_host_dirs.push(real_home.join(".config").join("opencode"))
                }
            }
        }
        Ok(ApprovedScope {
            dirs: Vec::new(),
            exact_files: vec![exact_file],
            other_host_dirs,
            other_host_files,
        })
    }
}

fn is_dir_or_live_dir_symlink(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) => meta.is_dir(),
        Err(_) => false,
    }
}

/// Platform inode identity for pre-commit verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
}

/// Snapshot of pre-commit expectations verified immediately before atomic
/// rename or unlink under the shared per-file lock.
#[derive(Debug, Clone)]
pub struct PreCommitExpectation {
    pub slot_path: PathBuf,
    pub approved_scope: ApprovedScope,
    pub locked_real_path: PathBuf,
    /// `None` if target was absent when inspected; `Some((sha256, identity))`
    /// if target existed.
    pub expected_existing: Option<(String, Option<FileIdentity>)>,
}

/// Result of resolving and validating a target file path against an [`ApprovedScope`].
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
/// regular file or an absent path strictly inside `scope` (and never inside
/// another host's roots or a forbidden system directory).
pub fn resolve_safe_target(target: &Path, scope: &ApprovedScope) -> Result<SafeTarget> {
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
                scope.check(&real)?;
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
            scope.check(&real)?;
            Ok(SafeTarget::Existing {
                real_path: real,
                mode: file_mode(&meta),
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let real = resolve_missing_target_real_path(target)?;
            scope.check(&real)?;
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
                let name = cur
                    .file_name()
                    .ok_or_else(|| anyhow!("path {} has no existing ancestor", target.display()))?;
                missing_tail.push(name.to_os_string());
                cur = cur
                    .parent()
                    .ok_or_else(|| anyhow!("path {} has no existing ancestor", target.display()))?;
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

/// Strictly read-only, non-opening best-effort real path resolution for
/// diagnostics and `--verify --json` reporting (including refused targets such
/// as symlinks outside approved roots, FIFOs, and dangling symlinks).
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if !path.is_absolute() {
        return path.to_path_buf();
    }
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    if let Ok(real) = canonicalize_existing_prefix(path) {
        return real;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(real_parent) = canonicalize_existing_prefix(parent) {
            return real_parent.join(name);
        }
    }
    path.to_path_buf()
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
/// blocking on a FIFO, returning `(bytes, mode, Option<FileIdentity>)` from the
/// same opened file descriptor.
pub fn read_regular_file_with_identity(
    real_path: &Path,
) -> Result<(Vec<u8>, u32, Option<FileIdentity>)> {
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
    let mode = file_mode(&meta);
    let identity = file_identity(&meta);
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .with_context(|| format!("failed to read {}", real_path.display()))?;
    Ok((buf, mode, identity))
}

/// Read a regular file at `real_path` safely without following symlinks or
/// blocking on a FIFO.
pub fn read_regular_file_bytes(real_path: &Path) -> Result<Vec<u8>> {
    let (bytes, _, _) = read_regular_file_with_identity(real_path)?;
    Ok(bytes)
}

/// Verify under the lock, immediately before commit (rename or unlink), that:
/// 1. `slot_path` still resolves inside `approved_scope` to the exact
///    `locked_real_path`;
/// 2. the file's existence, `(dev, ino)` identity, and SHA-256 bytes still
///    match what we inspected before staging.
pub fn verify_pre_commit(expectation: &PreCommitExpectation) -> Result<()> {
    let fresh = resolve_safe_target(&expectation.slot_path, &expectation.approved_scope)?;
    if fresh.real_path() != expectation.locked_real_path {
        bail!(
            "refusing commit: target real path changed under lock (locked {}, now {})",
            expectation.locked_real_path.display(),
            fresh.real_path().display()
        );
    }
    match (&expectation.expected_existing, &fresh) {
        (None, SafeTarget::Missing { .. }) => {
            if fs::symlink_metadata(&expectation.locked_real_path).is_ok() {
                bail!(
                    "refusing commit: target {} appeared concurrently before rename",
                    expectation.locked_real_path.display()
                );
            }
            Ok(())
        }
        (Some((expected_sha, expected_id)), SafeTarget::Existing { real_path, .. }) => {
            let (fresh_bytes, _, fresh_id) = read_regular_file_with_identity(real_path)?;
            if let (Some(exp), Some(cur)) = (expected_id, fresh_id) {
                if *exp != cur {
                    bail!(
                        "refusing commit: target {} was replaced concurrently (inode changed from {:?} to {:?})",
                        real_path.display(),
                        exp,
                        cur
                    );
                }
            }
            let fresh_sha = sha256_hex(&fresh_bytes);
            if fresh_sha != *expected_sha {
                bail!(
                    "refusing commit: target {} was modified concurrently before rename (hash changed)",
                    real_path.display()
                );
            }
            Ok(())
        }
        (None, SafeTarget::Existing { real_path, .. }) => {
            bail!(
                "refusing commit: expected absent target {}, but file appeared concurrently",
                real_path.display()
            )
        }
        (Some(_), SafeTarget::Missing { real_path }) => {
            bail!(
                "refusing commit: expected existing target {}, but file disappeared concurrently",
                real_path.display()
            )
        }
    }
}

/// Generate a unique sibling temporary path next to `target` matching the
/// exact validated naming pattern: `.<basename>.makakoo.<pid>.<uuid>.tmp`.
pub fn next_sibling_tmp_path(target: &Path) -> Result<PathBuf> {
    let parent = target
        .parent()
        .ok_or_else(|| anyhow!("target {} has no parent directory", target.display()))?;
    let basename = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("target {} has invalid UTF-8 file name", target.display()))?;
    Ok(parent.join(format!(
        ".{basename}.makakoo.{}.{}.tmp",
        std::process::id(),
        new_uuid_v4()
    )))
}

/// Strictly validate that `tmp_path` is a sibling temp file belonging to
/// `target_real_path` matching `.<basename>.makakoo.<pid>.<uuid>.tmp` and, if
/// present on disk, is a regular file (never a symlink or special file).
pub fn validate_pending_tmp_path(tmp_path: &Path, target_real_path: &Path) -> Result<()> {
    if !tmp_path.is_absolute() {
        bail!("refusing relative pending tmpPath {}", tmp_path.display());
    }
    if tmp_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!(
            "refusing pending tmpPath with parent traversal {}",
            tmp_path.display()
        );
    }

    let tmp_parent = tmp_path
        .parent()
        .ok_or_else(|| anyhow!("pending tmpPath {} has no parent", tmp_path.display()))?;
    let target_parent = target_real_path.parent().ok_or_else(|| {
        anyhow!(
            "target path {} has no parent directory",
            target_real_path.display()
        )
    })?;

    let tmp_parent_norm = canonicalize_existing_prefix(tmp_parent)?;
    let target_parent_norm = canonicalize_existing_prefix(target_parent)?;
    if tmp_parent_norm != target_parent_norm {
        bail!(
            "refusing pending tmpPath {} outside target directory {}",
            tmp_path.display(),
            target_parent_norm.display()
        );
    }

    let target_basename = target_real_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid target basename for {}", target_real_path.display()))?;
    let tmp_name = tmp_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid tmpPath basename for {}", tmp_path.display()))?;

    let expected_prefix = format!(".{target_basename}.makakoo.");
    let Some(rest) = tmp_name.strip_prefix(&expected_prefix) else {
        bail!(
            "refusing pending tmpPath {} not matching .{target_basename}.makakoo.<pid>.<uuid>.tmp",
            tmp_path.display()
        );
    };
    let Some(pid_and_uuid) = rest.strip_suffix(".tmp") else {
        bail!(
            "refusing pending tmpPath {} missing .tmp suffix",
            tmp_path.display()
        );
    };
    let Some((pid_part, uuid_part)) = pid_and_uuid.split_once('.') else {
        bail!(
            "refusing pending tmpPath {} with invalid <pid>.<uuid> segment",
            tmp_path.display()
        );
    };
    if pid_part.is_empty()
        || !pid_part.bytes().all(|b| b.is_ascii_digit())
        || pid_part.parse::<u32>().is_err()
    {
        bail!(
            "refusing pending tmpPath {} with invalid pid segment '{}'",
            tmp_path.display(),
            pid_part
        );
    }
    if !is_valid_uuid_hex(uuid_part) {
        bail!(
            "refusing pending tmpPath {} with invalid uuid segment '{}'",
            tmp_path.display(),
            uuid_part
        );
    }

    match fs::symlink_metadata(tmp_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("refusing symlinked pending tmpPath {}", tmp_path.display());
            }
            if !meta.file_type().is_file() {
                bail!(
                    "refusing non-regular pending tmpPath {}",
                    tmp_path.display()
                );
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => bail!("cannot inspect pending tmpPath {}: {e}", tmp_path.display()),
    }
}

/// Validate `tmp_path` strictly and unlink it only if it exists as a regular
/// sibling temp file. Never unlinks arbitrary paths or symlinks.
pub fn safe_unlink_pending_tmp(tmp_path: &Path, target_real_path: &Path) -> Result<()> {
    validate_pending_tmp_path(tmp_path, target_real_path)?;
    match fs::symlink_metadata(tmp_path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
            fs::remove_file(tmp_path).with_context(|| {
                format!("failed to unlink pending temp file {}", tmp_path.display())
            })?;
            Ok(())
        }
        Ok(_) => bail!(
            "refusing to unlink non-regular or symlinked pending tmpPath {}",
            tmp_path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => bail!("cannot inspect pending tmpPath {}: {e}", tmp_path.display()),
    }
}

fn is_valid_uuid_hex(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

/// Write `bytes` to `tmp_path` using `create_new` (`O_EXCL | O_NOFOLLOW`),
/// `fsync`, and explicit `chmod` to `mode`.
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
        #[cfg(not(unix))]
        {
            let _ = mode;
        }
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(tmp_path);
        return Err(e);
    }
    Ok(())
}

/// Complete a staged atomic write by re-verifying target real path, `(dev, ino)`,
/// and pre-write SHA-256 immediately before renaming `tmp_path` onto `real_path`.
pub fn commit_atomic_rename_verified(
    tmp_path: &Path,
    expectation: &PreCommitExpectation,
    before_commit_hook: Option<&dyn Fn(&Path)>,
) -> Result<()> {
    if let Some(hook) = before_commit_hook {
        hook(&expectation.locked_real_path);
    }
    if let Err(e) = verify_pre_commit(expectation) {
        let _ = fs::remove_file(tmp_path);
        return Err(e);
    }
    commit_atomic_rename(tmp_path, &expectation.locked_real_path)
}

/// Complete an unlink undo by re-verifying target real path, `(dev, ino)`, and
/// pre-write SHA-256 immediately before calling `remove_file`.
pub fn commit_unlink_verified(
    expectation: &PreCommitExpectation,
    before_commit_hook: Option<&dyn Fn(&Path)>,
) -> Result<()> {
    if let Some(hook) = before_commit_hook {
        hook(&expectation.locked_real_path);
    }
    verify_pre_commit(expectation)?;
    fs::remove_file(&expectation.locked_real_path).with_context(|| {
        format!(
            "failed to unlink {}",
            expectation.locked_real_path.display()
        )
    })?;
    sync_parent_dir(&expectation.locked_real_path);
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
    let tmp = next_sibling_tmp_path(real_path)?;
    stage_atomic_temp_file(&tmp, bytes, mode)?;
    commit_atomic_rename(&tmp, real_path)
}

fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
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

fn file_identity(meta: &fs::Metadata) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        Some(FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn isolated_env() -> (TempDir, PathEnv) {
        let tmp = TempDir::new().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        let mh = root.join("makakoo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&mh).unwrap();
        (tmp, PathEnv::isolated(home, mh))
    }

    #[cfg(unix)]
    #[test]
    fn codex_symlink_to_claude_or_arbitrary_home_file_is_refused() {
        let (_tmp, env) = isolated_env();
        fs::create_dir_all(env.home.join(".codex")).unwrap();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        let claude_md = env.home.join(".claude/CLAUDE.md");
        fs::write(&claude_md, "# Claude secret\n").unwrap();

        // Codex P1 #1 minimal case: ~/AGENTS.md -> ~/.claude/CLAUDE.md
        let agents_md = env.home.join("AGENTS.md");
        std::os::unix::fs::symlink(&claude_md, &agents_md).unwrap();
        let scope = MemoryHost::Codex.approved_scope(&env).unwrap();
        let err = resolve_safe_target(&agents_md, &scope).unwrap_err();
        assert!(
            err.to_string().contains("another host")
                || err.to_string().contains("outside approved roots"),
            "expected cross-host confinement refusal, got: {err}"
        );

        // ~/AGENTS.md -> ~/unrelated.md ($HOME as a whole must NOT be an approved root).
        fs::remove_file(&agents_md).unwrap();
        let unrelated = env.home.join("unrelated.md");
        fs::write(&unrelated, "# Unrelated\n").unwrap();
        std::os::unix::fs::symlink(&unrelated, &agents_md).unwrap();
        let err2 = resolve_safe_target(&agents_md, &scope).unwrap_err();
        assert!(
            err2.to_string().contains("outside approved roots"),
            "expected $HOME confinement refusal, got: {err2}"
        );

        // ~/AGENTS.md -> ~/.codex/my-agents.md IS inside Codex's own root.
        fs::remove_file(&agents_md).unwrap();
        let codex_inner = env.home.join(".codex/my-agents.md");
        fs::write(&codex_inner, "# Codex\n").unwrap();
        std::os::unix::fs::symlink(&codex_inner, &agents_md).unwrap();
        assert!(resolve_safe_target(&agents_md, &scope).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn shared_destination_symlink_refuses_target_host_too() {
        // Triage #5 (Codex P1-5): when ~/AGENTS.md -> ~/.claude/CLAUDE.md,
        // Claude's approved scope MUST also refuse ~/.claude/CLAUDE.md because
        // it resolves to another supported host's slot!
        let (_tmp, env) = isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        let claude_md = env.home.join(".claude/CLAUDE.md");
        fs::write(&claude_md, "# Claude\n").unwrap();
        std::os::unix::fs::symlink(&claude_md, env.home.join("AGENTS.md")).unwrap();

        let claude_scope = MemoryHost::Claude.approved_scope(&env).unwrap();
        let err = resolve_safe_target(&claude_md, &claude_scope).unwrap_err();
        assert!(
            err.to_string().contains("another host"),
            "expected shared-destination refusal from Claude side, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn regular_file_or_dangling_link_dotdir_does_not_count_as_present() {
        let (_tmp, env) = isolated_env();

        // Codex P1 #1 minimal case: regular file ~/.codex without binary or slot.
        fs::write(env.home.join(".codex"), "not a directory\n").unwrap();
        assert!(!MemoryHost::Codex.is_present(&env));

        // Dangling symlink ~/.codex.
        fs::remove_file(env.home.join(".codex")).unwrap();
        std::os::unix::fs::symlink(env.home.join("nonexistent-dir"), env.home.join(".codex"))
            .unwrap();
        assert!(!MemoryHost::Codex.is_present(&env));

        // Regular file ~/.claude and dangling ~/.gemini.
        fs::write(env.home.join(".claude"), "not a dir").unwrap();
        assert!(!MemoryHost::Claude.is_present(&env));
        std::os::unix::fs::symlink(env.home.join("missing"), env.home.join(".gemini")).unwrap();
        assert!(!MemoryHost::Gemini.is_present(&env));

        // Real directory ~/.codex counts as present.
        fs::remove_file(env.home.join(".codex")).unwrap();
        fs::create_dir_all(env.home.join(".codex")).unwrap();
        assert!(MemoryHost::Codex.is_present(&env));
    }

    #[cfg(unix)]
    #[test]
    fn validate_pending_tmp_path_rejects_unrelated_wrong_name_and_symlinks() {
        let (_tmp, env) = isolated_env();
        fs::create_dir_all(env.home.join(".claude")).unwrap();
        let target = env.home.join(".claude/CLAUDE.md");
        fs::write(&target, "ok").unwrap();

        // Valid sibling temp path passes.
        let good_tmp = next_sibling_tmp_path(&target).unwrap();
        fs::write(&good_tmp, "staged").unwrap();
        assert!(validate_pending_tmp_path(&good_tmp, &target).is_ok());

        // Unrelated file in another dir is refused.
        let victim = env.home.join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        assert!(validate_pending_tmp_path(&victim, &target).is_err());

        // Wrong filename in same dir (e.g. CLAUDE.leftover.tmp) is refused.
        let bad_name = env.home.join(".claude/CLAUDE.leftover.tmp");
        fs::write(&bad_name, "keep").unwrap();
        assert!(validate_pending_tmp_path(&bad_name, &target).is_err());

        // Symlink with matching name is refused and never unlinked.
        let sym_tmp = next_sibling_tmp_path(&target).unwrap();
        std::os::unix::fs::symlink(&victim, &sym_tmp).unwrap();
        assert!(safe_unlink_pending_tmp(&sym_tmp, &target).is_err());
        assert!(victim.exists());
        assert!(fs::symlink_metadata(&sym_tmp).is_ok());
    }

    #[test]
    fn four_host_slot_path_resolution_is_cross_platform_and_exact() {
        let root = if cfg!(windows) {
            PathBuf::from(r"C:\Users\alice")
        } else {
            PathBuf::from("/tmp/alice")
        };
        let mh = root.join("MAKAKOO");
        let mut env = PathEnv::isolated(root.clone(), mh);

        // Default resolution for all 4 bounded hosts:
        assert_eq!(
            MemoryHost::Codex.resolve_slot_path(&env),
            root.join("AGENTS.md")
        );
        assert_ne!(
            MemoryHost::Codex.resolve_slot_path(&env),
            root.join(".codex").join("AGENTS.md")
        );
        assert_eq!(
            MemoryHost::Claude.resolve_slot_path(&env),
            root.join(".claude").join("CLAUDE.md")
        );
        assert_eq!(
            MemoryHost::Gemini.resolve_slot_path(&env),
            root.join(".gemini").join("GEMINI.md")
        );
        assert_eq!(
            MemoryHost::OpenCode.resolve_slot_path(&env),
            root.join(".config").join("opencode").join("opencode.json")
        );

        // Empty CLAUDE_CONFIG_DIR falls back to ~/.claude/CLAUDE.md (never relative).
        env.claude_config_dir = Some(PathBuf::from(""));
        assert_eq!(
            MemoryHost::Claude.resolve_slot_path(&env),
            root.join(".claude").join("CLAUDE.md")
        );

        // CODEX_HOME override does NOT redirect Codex away from $HOME/AGENTS.md.
        env.codex_home = Some(root.join("custom-codex"));
        assert_eq!(
            MemoryHost::Codex.resolve_slot_path(&env),
            root.join("AGENTS.md")
        );

        // OpenCode env precedence: OPENCODE_CONFIG > OPENCODE_HOME > XDG_CONFIG_HOME > default.
        let xdg = root.join("xdg");
        let oc_home = root.join("oc-home");
        let oc_cfg = root.join("custom").join("oc.json");
        env.xdg_config_home = Some(xdg.clone());
        assert_eq!(
            MemoryHost::OpenCode.resolve_slot_path(&env),
            xdg.join("opencode").join("opencode.json")
        );
        env.opencode_home = Some(oc_home.clone());
        assert_eq!(
            MemoryHost::OpenCode.resolve_slot_path(&env),
            oc_home.join("opencode.json")
        );
        env.opencode_config = Some(oc_cfg.clone());
        assert_eq!(MemoryHost::OpenCode.resolve_slot_path(&env), oc_cfg);

        // On Windows, verify no resolved slot path mixes forward slashes.
        #[cfg(windows)]
        for &host in MemoryHost::ALL {
            let s = host.resolve_slot_path(&env).to_string_lossy().to_string();
            assert!(!s.contains('/'), "mixed slash in Windows path: {s}");
        }
    }

    #[test]
    fn override_dir_equal_to_home_is_refused() {
        let (_tmp, mut env) = isolated_env();
        env.codex_home = Some(env.home.clone());
        assert!(
            MemoryHost::Codex.approved_scope(&env).is_err(),
            "CODEX_HOME=$HOME must be refused"
        );
        env.codex_home = None;

        env.claude_config_dir = Some(env.home.clone());
        assert!(
            MemoryHost::Claude.approved_scope(&env).is_err(),
            "CLAUDE_CONFIG_DIR=$HOME must be refused"
        );
        env.claude_config_dir = None;

        env.opencode_home = Some(env.home.clone());
        assert!(
            MemoryHost::OpenCode.approved_scope(&env).is_err(),
            "OPENCODE_HOME=$HOME must be refused"
        );
    }
}
