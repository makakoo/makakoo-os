//! MCP-server propagation for the infect parasite.
//!
//! `harvey infect` historically wrote bootstrap markdown into each
//! infected CLI's instructions slot but never touched the CLI's MCP
//! configuration — so a bootstrap could promise tools (`harvey_describe_video`)
//! that the CLI couldn't actually call (vibe drift caught 2026-04-18).
//!
//! This module closes that gap. It owns:
//!
//!   * `McpServerSpec` — the canonical `harvey` server entry every CLI
//!     must register.
//!   * `McpTarget` — the seven (and growing) CLIs we infect, each with
//!     metadata describing where its MCP config lives and what format
//!     it uses.
//!   * Adapters (in `adapters/`) — one per format family. JSON covers
//!     5 CLIs; the two TOML CLIs (Codex inline-table, Vibe array-of-tables)
//!     each get a dedicated writer because their schemas are incompatible.
//!   * Drift detection (in `drift.rs`) — catches missing servers, stale
//!     paths, broken symlinks, recursive symlinks.
//!
//! Every write is idempotent, format-preserving, and atomic.

#![allow(dead_code)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::infect::custom::CustomHost;

pub mod adapters;
pub mod deep;
pub mod drift;
pub mod target;

pub use target::{McpFormat, McpTarget};

/// The canonical `harvey` MCP server entry. Every infected CLI must
/// register this one server. Other servers (Cursor's GitKraken, etc.)
/// are preserved untouched — we only ever upsert by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerSpec {
    /// Server alias as stored in the CLI's config. Always `"harvey"`.
    pub name: String,
    /// Absolute path to the `makakoo-mcp` binary.
    pub command: String,
    /// Arguments — empty for stdio.
    pub args: Vec<String>,
    /// Environment variables passed to the spawned MCP process.
    /// `BTreeMap` (not `HashMap`) so JSON/TOML writes are deterministic
    /// across runs — without this, idempotency checks would fail on
    /// HashMap iteration order alone.
    pub env: BTreeMap<String, String>,
    /// Environment variable names the host should forward from its own
    /// process environment without serialising their values into config.
    /// Only adapters with an explicit name-forwarding mechanism use this.
    pub forward_env: Vec<String>,
    /// Optional usage hint surfaced by some CLIs (vibe shows it as a
    /// tool description suffix).
    pub prompt: Option<String>,
}

impl McpServerSpec {
    /// Build the canonical spec. `home` resolves `MAKAKOO_HOME`/`HARVEY_HOME`
    /// env values; `mcp_binary` is the path to `makakoo-mcp` resolved by
    /// [`resolve_mcp_binary`]. If the caller passes None, fall back to the
    /// bare command name so the host CLI can use its own PATH instead of a
    /// stale hardcoded cargo path.
    pub fn default_harvey(home: &Path, mcp_binary: Option<&Path>) -> Self {
        let command = mcp_binary
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| mcp_binary_filename().to_string());
        let home_str = home.to_string_lossy().to_string();
        let mut env = BTreeMap::new();
        env.insert("MAKAKOO_HOME".to_string(), home_str.clone());
        env.insert("HARVEY_HOME".to_string(), home_str.clone());
        // No PYTHONPATH — the Rust MCP binary is self-contained; Python
        // subprocesses it shells into (knowledge_ingest → ingest.py) are
        // themselves self-contained. Library imports like `from core.*`
        // are resolved by `build_skill_env` inserting lib-hte + lib-harvey-core
        // /src/ paths at skill-dispatch time, not here.
        //
        // v0.1-public state: harvey-os/ is archived. Any PYTHONPATH
        // entry pointing at it would just be noise — Python silently
        // ignores non-existent sys.path entries, but stale config is
        // still a footgun for future debugging.
        Self {
            name: "harvey".to_string(),
            command,
            args: Vec::new(),
            env,
            forward_env: [
                "AIL_API_KEY",
                "SWITCHAI_KEY",
                "LLM_API_KEY",
                "AIL_BASE_URL",
                "LLM_BASE_URL",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            prompt: Some(
                "Harvey/Makakoo native MCP — 41 tools incl. \
                 harvey_describe_image / harvey_describe_audio / \
                 harvey_describe_video for any media URL or local file. \
                 ALWAYS call these for YouTube / screenshots / voice notes \
                 instead of falling back to web_search."
                    .to_string(),
            ),
        }
    }
}

/// Outcome of a single sync operation against one CLI target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    /// Target had no harvey entry; we added one.
    Added,
    /// Target had a stale harvey entry; we replaced it.
    Updated,
    /// Target already had the correct entry; no write performed.
    Unchanged,
    /// Dry-run: would have written this diff (no file touched).
    WouldChange { kind: ChangeKind },
    /// Target's parent dir doesn't exist (CLI not installed); skipped.
    Skipped { reason: String },
    /// Hard error; target left untouched.
    Error { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Add,
    Update,
}

/// One MCP-config write outcome. Name-keyed (not `McpTarget`-keyed) so
/// built-in targets and runtime-registered custom hosts share one report
/// shape, one set of counts, and one summary printer.
#[derive(Debug, Clone)]
pub struct McpSyncResult {
    /// `harvey`-server host name — a built-in target's short name
    /// (`"claude"`) or a custom host's registry name (`"grok"`).
    pub name: Cow<'static, str>,
    /// Absolute config path that was (or would be) written.
    pub path: PathBuf,
    pub outcome: SyncOutcome,
}

/// Aggregate report of running mcp sync across every target.
#[derive(Debug, Default)]
pub struct McpSyncReport {
    pub results: Vec<McpSyncResult>,
    pub dry_run: bool,
    pub verify_only: bool,
}

impl McpSyncReport {
    pub fn added(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, SyncOutcome::Added))
            .count()
    }
    pub fn updated(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, SyncOutcome::Updated))
            .count()
    }
    pub fn unchanged(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, SyncOutcome::Unchanged))
            .count()
    }
    pub fn would_change(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, SyncOutcome::WouldChange { .. }))
            .count()
    }
    pub fn skipped(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, SyncOutcome::Skipped { .. }))
            .count()
    }
    pub fn errors(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, SyncOutcome::Error { .. }))
            .count()
    }
    pub fn human_summary(&self) -> String {
        let mut out = String::new();
        let header = if self.verify_only {
            "makakoo infect --verify (mcp)"
        } else if self.dry_run {
            "makakoo infect --mcp --dry-run"
        } else {
            "makakoo infect --mcp"
        };
        out.push_str(&format!("{header} — {} target(s)\n", self.results.len()));
        for r in &self.results {
            let tag = match &r.outcome {
                SyncOutcome::Added => "added",
                SyncOutcome::Updated => "updated",
                SyncOutcome::Unchanged => "unchanged",
                SyncOutcome::WouldChange { kind } => match kind {
                    ChangeKind::Add => "would-add",
                    ChangeKind::Update => "would-update",
                },
                SyncOutcome::Skipped { .. } => "skipped",
                SyncOutcome::Error { .. } => "error",
            };
            out.push_str(&format!(
                "  {:<10} {:<14} {}\n",
                r.name,
                tag,
                r.path.display(),
            ));
            if let SyncOutcome::Error { message } = &r.outcome {
                out.push_str(&format!("    ! {message}\n"));
            }
            if let SyncOutcome::Skipped { reason } = &r.outcome {
                out.push_str(&format!("    : {reason}\n"));
            }
        }
        out
    }
}

/// Run mcp sync across every target known to the infect system.
///
/// `cli_home` is OS-level $HOME (where CLI dotdirs live).
/// `makakoo_home` is `$MAKAKOO_HOME` (used to populate the spec's env).
/// `dry_run`: when true, no files are written; outcomes are
/// `WouldChange` for any target that would be touched.
/// `targets`: when `Some`, restricts the run to that subset (matched
/// by short name, e.g. `["claude", "vibe"]`).
pub fn sync_all(
    cli_home: &Path,
    makakoo_home: &Path,
    mcp_binary: Option<&Path>,
    dry_run: bool,
    targets: Option<&[String]>,
    custom_hosts: &[CustomHost],
) -> McpSyncReport {
    let spec = McpServerSpec::default_harvey(makakoo_home, mcp_binary);
    let mut report = McpSyncReport {
        dry_run,
        verify_only: false,
        ..Default::default()
    };
    for target in McpTarget::all() {
        if let Some(filter) = targets {
            if !filter.iter().any(|n| n == target.short_name()) {
                continue;
            }
        }
        let outcome = sync_one(cli_home, makakoo_home, target, &spec, dry_run);
        report.results.push(McpSyncResult {
            name: target.short_name().into(),
            path: target.config_path_for_home(cli_home),
            outcome,
        });
    }
    // Runtime-registered custom hosts (config/cli_hosts.json). Only those
    // that declared an MCP config participate here; bootstrap-only custom
    // hosts are handled by the markdown writer, not this loop.
    for host in custom_hosts {
        let (Some(format), Some(rel)) = (host.mcp_format_enum(), host.mcp_path.as_deref()) else {
            continue;
        };
        if let Some(filter) = targets {
            if !filter.iter().any(|n| n == &host.name) {
                continue;
            }
        }
        let path = cli_home.join(rel);
        // Custom hosts never get Codex's model_instructions_file hack —
        // they either read their bootstrap slot natively or don't need it.
        let outcome = if !dry_run && path.parent().is_some_and(|p| p.exists()) {
            let path_env = crate::infect::memory::safe_fs::PathEnv::for_home(
                cli_home.to_path_buf(),
                makakoo_home.to_path_buf(),
            );
            match crate::infect::memory::safe_fs::canonicalize_existing_prefix(&path).and_then(
                |canon| {
                    crate::infect::config_lock::ConfigFileLock::acquire_for_path(
                        &path_env.home,
                        path_env.xdg_state_home(),
                        &canon,
                    )
                },
            ) {
                Ok(_lock) => sync_one_at(&path, format, &spec, false, None),
                Err(e) => SyncOutcome::Error {
                    message: format!("failed to lock {}: {e}", path.display()),
                },
            }
        } else {
            sync_one_at(&path, format, &spec, dry_run, None)
        };
        report.results.push(McpSyncResult {
            name: Cow::Owned(host.name.clone()),
            path,
            outcome,
        });
    }
    report
}

/// Sync a single target. Dispatches to the matching adapter based on
/// the target's `format`.
pub fn sync_one(
    home: &Path,
    makakoo_home: &Path,
    target: &McpTarget,
    spec: &McpServerSpec,
    dry_run: bool,
) -> SyncOutcome {
    sync_one_with_hook(home, makakoo_home, target, spec, dry_run, None)
}

/// Variant of [`sync_one`] exposing a deterministic pre-lock hook so tests can
/// verify that a concurrent revocation is observed inside the shared per-file
/// lock before Codex writes `model_instructions_file`.
pub fn sync_one_with_hook(
    home: &Path,
    makakoo_home: &Path,
    target: &McpTarget,
    spec: &McpServerSpec,
    dry_run: bool,
    before_lock: Option<&dyn Fn(&Path)>,
) -> SyncOutcome {
    let path = target.config_path_for_home(home);
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            return SyncOutcome::Skipped {
                reason: format!("not installed (no config dir at {})", parent.display()),
            };
        }
    }

    if let Some(hook) = before_lock {
        hook(&path);
    }

    let path_env = crate::infect::memory::safe_fs::PathEnv::for_home(
        home.to_path_buf(),
        makakoo_home.to_path_buf(),
    );

    // Acquire the shared per-file lock on real writes so MCP sync cannot race
    // with concurrent scoped memory infect/uninfect on the same config file.
    let _file_lock = if !dry_run {
        match crate::infect::memory::safe_fs::canonicalize_existing_prefix(&path).and_then(
            |canon| {
                crate::infect::config_lock::ConfigFileLock::acquire_for_path(
                    &path_env.home,
                    path_env.xdg_state_home(),
                    &canon,
                )
            },
        ) {
            Ok(l) => Some(l),
            Err(e) => {
                return SyncOutcome::Error {
                    message: format!("failed to lock {}: {e}", path.display()),
                }
            }
        }
    } else {
        None
    };

    // Codex is the only built-in whose bootstrap must be wired via
    // `model_instructions_file`. Re-check HOME-scoped revocation state INSIDE
    // the lock. Fail closed with an explicit error on corrupt/unreadable state
    // (never silently drop existing `model_instructions_file`).
    let mif = if matches!(target.format(), McpFormat::TomlInlineTable) {
        let state = match crate::infect::memory::state::load_state_readonly(
            &path_env.home,
            path_env.xdg_state_home(),
        ) {
            Ok(s) => s,
            Err(e) => {
                return SyncOutcome::Error {
                    message: format!(
                        "refusing codex config sync because memory-infect state is invalid: {e}"
                    ),
                }
            }
        };
        if state.is_revoked(target.short_name()) {
            // Never add `model_instructions_file` for a revoked host, and never
            // silently remove one that was already present (adapters::codex::sync
            // leaves any existing key untouched when passed `None`).
            None
        } else {
            Some(crate::infect::canonical_bootstrap_path(makakoo_home))
        }
    } else {
        None
    };
    sync_one_at(&path, target.format(), spec, dry_run, mif.as_deref())
}

/// Sync the harvey MCP server into an explicit config `path` using the
/// given `format`. Shared by built-in targets ([`sync_one`]) and
/// runtime-registered custom hosts ([`sync_all`]).
///
/// `model_instructions_file` is Codex's bootstrap-injection knob — pass
/// `None` for every other format/host.
pub fn sync_one_at(
    path: &Path,
    format: McpFormat,
    spec: &McpServerSpec,
    dry_run: bool,
    model_instructions_file: Option<&Path>,
) -> SyncOutcome {
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            return SyncOutcome::Skipped {
                reason: format!("not installed (no config dir at {})", parent.display()),
            };
        }
    }
    match format {
        McpFormat::JsonMcpServers => adapters::json::sync(path, spec, dry_run, false),
        McpFormat::JsonOpencode => adapters::json::sync(path, spec, dry_run, true),
        McpFormat::TomlInlineTable => {
            // Codex doesn't read ~/AGENTS.md from $HOME by default — its
            // walk-up search stops at project markers, so the home-level
            // pointer never reaches it. We patch the canonical bootstrap
            // path directly into ~/.codex/config.toml via
            // `model_instructions_file`, which Codex DOES load every
            // session. (2026-04-25 live-test fix.)
            adapters::codex::sync(path, spec, dry_run, model_instructions_file)
        }
        McpFormat::TomlArrayOfTables => adapters::vibe::sync(path, spec, dry_run),
        McpFormat::TomlSimple => adapters::toml_simple::sync(path, spec, dry_run),
    }
}

/// Resolve the installed `makakoo-mcp` binary path for infected MCP configs.
///
/// Resolution order:
/// 1. `$MAKAKOO_MCP_BIN`, if it points at an existing executable/file.
/// 2. Sibling of the currently running `makakoo` binary (curl/Homebrew/tarball
///    installs put `makakoo` and `makakoo-mcp` in the same directory).
/// 3. `makakoo-mcp` on `$PATH`.
/// 4. `~/.cargo/bin/makakoo-mcp`, but only if it actually exists.
///
/// Returns `None` when no usable path is found. The caller then writes the bare
/// `makakoo-mcp` command instead of poisoning fresh installs with a dead
/// `~/.cargo/bin` path.
pub fn resolve_mcp_binary() -> Option<PathBuf> {
    resolve_mcp_binary_from(
        std::env::var_os("MAKAKOO_MCP_BIN"),
        std::env::current_exe().ok(),
        std::env::var_os("PATH"),
        dirs::home_dir(),
    )
}

fn resolve_mcp_binary_from(
    env_bin: Option<OsString>,
    current_exe: Option<PathBuf>,
    path_var: Option<OsString>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(p) = env_bin.and_then(existing_file) {
        return Some(p);
    }
    if let Some(exe) = current_exe {
        if let Some(parent) = exe.parent() {
            if let Some(p) = existing_file(parent.join(mcp_binary_filename())) {
                return Some(p);
            }
        }
    }
    if let Some(path_var) = path_var {
        if let Some(p) = find_binary_on_path(&path_var, mcp_binary_filename()) {
            return Some(p);
        }
    }
    if let Some(home) = home {
        if let Some(p) = existing_file(home.join(".cargo/bin").join(mcp_binary_filename())) {
            return Some(p);
        }
    }
    None
}

fn find_binary_on_path(path_var: &OsString, binary: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        if let Some(p) = existing_file(dir.join(binary)) {
            return Some(p);
        }
        #[cfg(windows)]
        for ext in &["exe", "cmd", "bat"] {
            if let Some(p) = existing_file(dir.join(binary).with_extension(ext)) {
                return Some(p);
            }
        }
    }
    None
}

fn existing_file<P: Into<PathBuf>>(path: P) -> Option<PathBuf> {
    let path = path.into();
    if path.is_file() {
        Some(path.canonicalize().unwrap_or(path))
    } else {
        None
    }
}

#[cfg(windows)]
fn mcp_binary_filename() -> &'static str {
    "makakoo-mcp.exe"
}

#[cfg(not(windows))]
fn mcp_binary_filename() -> &'static str {
    "makakoo-mcp"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    #[cfg(unix)]
    fn default_harvey_uses_canonical_env() {
        // v0.1-public: canonical env is MAKAKOO_HOME + HARVEY_HOME only.
        // PYTHONPATH is explicitly absent — harvey-os is archived, and
        // library imports are wired by build_skill_env at skill-dispatch
        // time rather than leaking into every MCP child's environment.
        let home = PathBuf::from("/Users/test/MAKAKOO");
        let bin = PathBuf::from("/opt/cargo/bin/makakoo-mcp");
        let spec = McpServerSpec::default_harvey(&home, Some(&bin));
        assert_eq!(spec.name, "harvey");
        assert_eq!(spec.command, "/opt/cargo/bin/makakoo-mcp");
        assert!(spec.args.is_empty());
        assert_eq!(spec.env.get("MAKAKOO_HOME").unwrap(), "/Users/test/MAKAKOO");
        assert_eq!(spec.env.get("HARVEY_HOME").unwrap(), "/Users/test/MAKAKOO");
        assert!(
            !spec.env.contains_key("PYTHONPATH"),
            "PYTHONPATH must not be in canonical env after harvey-os retirement"
        );
        assert_eq!(
            spec.forward_env,
            [
                "AIL_API_KEY",
                "SWITCHAI_KEY",
                "LLM_API_KEY",
                "AIL_BASE_URL",
                "LLM_BASE_URL",
            ]
        );
        assert!(!spec.forward_env.iter().any(|name| name == "OPENAI_API_KEY"));
        assert!(spec
            .prompt
            .as_deref()
            .unwrap()
            .contains("harvey_describe_video"));
    }

    #[test]
    fn default_harvey_falls_back_to_bare_command_when_unspecified() {
        let home = PathBuf::from("/h/MAKAKOO");
        let spec = McpServerSpec::default_harvey(&home, None);
        assert_eq!(spec.command, mcp_binary_filename());
    }

    #[test]
    fn resolve_mcp_binary_prefers_sibling_of_current_exe() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join("makakoo");
        let mcp = bin_dir.join(mcp_binary_filename());
        std::fs::write(&exe, b"kernel").unwrap();
        std::fs::write(&mcp, b"mcp").unwrap();

        let resolved = resolve_mcp_binary_from(
            None,
            Some(exe),
            Some(OsString::new()),
            Some(dir.path().join("home")),
        )
        .unwrap();
        assert_eq!(resolved, mcp.canonicalize().unwrap());
    }

    #[test]
    fn resolve_mcp_binary_uses_path_before_cargo_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path_dir = dir.path().join("path-bin");
        let home_bin = dir.path().join("home/.cargo/bin");
        std::fs::create_dir_all(&path_dir).unwrap();
        std::fs::create_dir_all(&home_bin).unwrap();
        let path_mcp = path_dir.join(mcp_binary_filename());
        let cargo_mcp = home_bin.join(mcp_binary_filename());
        std::fs::write(&path_mcp, b"path").unwrap();
        std::fs::write(&cargo_mcp, b"cargo").unwrap();

        let resolved = resolve_mcp_binary_from(
            None,
            None,
            Some(OsString::from(path_dir.as_os_str())),
            Some(dir.path().join("home")),
        )
        .unwrap();
        assert_eq!(resolved, path_mcp.canonicalize().unwrap());
    }

    #[test]
    fn report_human_summary_lists_every_target() {
        let report = McpSyncReport {
            results: vec![
                McpSyncResult {
                    name: "claude".into(),
                    path: PathBuf::from("/h/.claude.json"),
                    outcome: SyncOutcome::Added,
                },
                McpSyncResult {
                    name: "vibe".into(),
                    path: PathBuf::from("/h/.vibe/config.toml"),
                    outcome: SyncOutcome::Unchanged,
                },
            ],
            dry_run: false,
            verify_only: false,
        };
        let txt = report.human_summary();
        assert!(txt.contains("claude"));
        assert!(txt.contains("vibe"));
        assert!(txt.contains("added"));
        assert!(txt.contains("unchanged"));
    }

    #[test]
    fn skipped_when_target_dir_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let report = sync_all(tmp.path(), tmp.path(), None, true, None, &[]);
        // Every target should be skipped because tmpdir has no CLI dirs.
        assert!(report.skipped() > 0);
        assert_eq!(report.added(), 0);
    }

    #[test]
    fn codex_mcp_sync_fails_closed_on_corrupt_state_without_dropping_existing_mif() {
        // Triage #4: corrupt/incomplete state returns Error and never removes existing mif.
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let cfg = home.join(".codex/config.toml");
        let original = "model_instructions_file = \"/existing/global.md\"\n";
        std::fs::write(&cfg, original).unwrap();

        let state_path = crate::infect::memory::state::state_file_path(&home, None);
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(&state_path, r#"{"schemaVersion": 1}"#).unwrap();

        let spec = McpServerSpec::default_harvey(&home, None);
        let outcome = sync_one(&home, &home, &McpTarget::Codex, &spec, false);
        assert!(
            matches!(outcome, SyncOutcome::Error { ref message } if message.contains("memory-infect state")),
            "expected explicit fail-closed Error, got {outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            original,
            "existing model_instructions_file must never be dropped on corrupt state"
        );
    }

    #[test]
    fn codex_mcp_sync_never_adds_and_never_removes_mif_when_revoked_and_catches_race() {
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let cfg = home.join(".codex/config.toml");
        let spec = McpServerSpec::default_harvey(&home, None);

        // 1. Concurrent revoke right before Codex MCP sync takes lock -> mif NOT added.
        let home_clone = home.clone();
        let hook = move |_p: &Path| {
            crate::infect::memory::state::mutate_state(&home_clone, None, |st| {
                st.set_revoked("codex", "concurrent-revoke");
                Ok(())
            })
            .unwrap();
        };
        let o1 = sync_one_with_hook(&home, &home, &McpTarget::Codex, &spec, false, Some(&hook));
        assert_eq!(o1, SyncOutcome::Added);
        let text1 = std::fs::read_to_string(&cfg).unwrap();
        assert!(text1.contains("[mcp_servers.harvey]"));
        assert!(
            !text1.contains("model_instructions_file"),
            "revoked codex must not receive model_instructions_file: {text1}"
        );

        // 2. Existing model_instructions_file is NEVER silently removed when revoked.
        std::fs::write(&cfg, "model_instructions_file = \"/user/custom.md\"\n").unwrap();
        let o2 = sync_one(&home, &home, &McpTarget::Codex, &spec, false);
        assert_eq!(o2, SyncOutcome::Updated);
        let text2 = std::fs::read_to_string(&cfg).unwrap();
        assert!(text2.contains("model_instructions_file = \"/user/custom.md\""));
        assert!(text2.contains("[mcp_servers.harvey]"));
        // Second sync is Unchanged (no flapping!).
        assert_eq!(
            sync_one(&home, &home, &McpTarget::Codex, &spec, false),
            SyncOutcome::Unchanged
        );
    }
}
