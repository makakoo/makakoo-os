//! Memory-only host registry, file ownership, and verification matrix.
//!
//! Every test runs against the real compiled `makakoo` binary inside a fresh
//! temporary `HOME`, `MAKAKOO_HOME`, and `PATH` with all host override env vars
//! cleared so the real user environment is never read or modified.
//!
//! Unix-only: on Windows `dirs::home_dir()` resolves the profile through the
//! Known Folder API and ignores `HOME`/`USERPROFILE`, so CLI subprocesses
//! cannot be sandboxed by env var. Windows path-resolution and separator logic
//! is covered by cross-platform unit tests in `src/infect/{slots,pointer,memory}`.
#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn makakoo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_makakoo"))
}

fn watchdog_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("plugins-core/watchdog-infect/watchdog.py")
}

#[derive(Debug, Clone, Copy)]
struct HostCase {
    id: &'static str,
    presence_dir: &'static str,
    slot_rel: &'static str,
    format: &'static str,
    entry: &'static str,
    initial_content: &'static [u8],
    /// Pre-existing quirky file for byte-exact round-trip + mode preservation.
    quirky_content: &'static [u8],
    /// Unmanaged block matching the host format (for `not-owned` verify status).
    unmanaged_content: &'static [u8],
    /// Malformed syntax matching the host format (for `refused` verify status).
    malformed_content: &'static [u8],
}

/// Representative slots used by the conflict and watchdog fixtures.
const FIXTURE_HOSTS: [HostCase; 3] = [
    HostCase {
        id: "claude",
        presence_dir: ".claude",
        slot_rel: ".claude/CLAUDE.md",
        format: "markdown",
        entry: "block:makakoo:infect-memory",
        initial_content: b"# Claude User Rules\n",
        quirky_content: b"\xef\xbb\xbf# Claude BOM\r\nline 2\r\n",
        unmanaged_content: b"<!-- makakoo:infect-memory START v1 -->\nunmanaged claude\n<!-- makakoo:infect-memory END -->\n",
        malformed_content: b"# Claude\n<!-- makakoo:infect-memory END -->\n<!-- makakoo:infect-memory START v1 -->\n",
    },
    HostCase {
        id: "gemini",
        presence_dir: ".gemini",
        slot_rel: ".gemini/GEMINI.md",
        format: "markdown",
        entry: "block:makakoo:infect-memory",
        initial_content: b"# Gemini User Rules\n",
        quirky_content: b"A\n\n",
        unmanaged_content: b"<!-- makakoo:infect-memory START v1 -->\nunmanaged gemini\n<!-- makakoo:infect-memory END -->\n",
        malformed_content: b"<!-- makakoo:infect-memory START v1 -->\na\n<!-- makakoo:infect-memory END -->\n<!-- makakoo:infect-memory START v1 -->\nb\n<!-- makakoo:infect-memory END -->\n",
    },
    HostCase {
        id: "opencode",
        presence_dir: ".config/opencode",
        slot_rel: ".config/opencode/opencode.json",
        format: "opencode-json",
        entry: "/instructions[makakoo:memory-instructions]",
        initial_content: b"{\n  \"theme\": \"dark\"\n}\n",
        quirky_content: b"{\n    \"z_custom\":   42,\n    \"theme\": \"dark\",\n    \"instructions\": [\n        \"local-guide.md\"\n    ]\n}\n",
        unmanaged_content: b"{\"theme\":\"dark\",\"instructions\":[\"[makakoo:infect-memory v1] unmanaged\"]}\n",
        malformed_content: b"{ not valid json !!!",
    },
];

impl HostCase {
    fn is_opencode(self) -> bool {
        self.id == "opencode"
    }

    fn slot_path(self, home: &Path) -> PathBuf {
        home.join(self.slot_rel)
    }

    fn presence_path(self, home: &Path) -> PathBuf {
        home.join(self.presence_dir)
    }

    fn contains_memory_entry(self, text: &str, makakoo_home: &Path) -> bool {
        if self.is_opencode() {
            let expected_path = makakoo_home
                .join("bootstrap/memory-instructions.md")
                .to_string_lossy()
                .to_string();
            serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v.get("instructions")?.as_array().cloned())
                .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some(&expected_path)))
        } else {
            text.contains("<!-- makakoo:infect-memory START v1 -->")
                && text.contains("<!-- makakoo:infect-memory END -->")
        }
    }

    fn contains_legacy_marker(self, text: &str) -> bool {
        if self.is_opencode() {
            text.contains("[harvey:infect-global")
        } else {
            text.contains("harvey:infect-global")
        }
    }

    fn tamper_owned_block(self, raw: &str) -> String {
        if self.is_opencode() {
            assert!(
                raw.contains("memory-instructions.md"),
                "missing OpenCode instruction path in:\n{raw}"
            );
            raw.replace("memory-instructions.md", "memory-instructions-tampered.md")
        } else {
            assert!(
                raw.contains("Cross-session shared memory"),
                "missing Markdown memory text"
            );
            raw.replace("Cross-session shared memory", "USER TAMPERED BLOCK")
        }
    }

    fn edit_elsewhere(self, raw: &str) -> String {
        if self.is_opencode() {
            raw.replace("\"dark\"", "\"solarized\"")
        } else {
            format!("{}# User footer added after infect\n", raw)
        }
    }
}

struct Sandbox {
    _root: TempDir,
    home: PathBuf,
    makakoo_home: PathBuf,
    bin_dir: PathBuf,
    outside: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let canonical = fs::canonicalize(root.path()).unwrap();
        let home = canonical.join("home");
        let makakoo_home = canonical.join("makakoo");
        let bin_dir = canonical.join("bin");
        let outside = canonical.join("outside");
        for d in [&home, &makakoo_home, &bin_dir, &outside] {
            fs::create_dir_all(d).unwrap();
        }
        Self {
            _root: root,
            home,
            makakoo_home,
            bin_dir,
            outside,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(makakoo_bin());
        c.args(args)
            .env("HOME", &self.home)
            .env("MAKAKOO_HOME", &self.makakoo_home)
            .env("HARVEY_HOME", &self.makakoo_home)
            .env("PATH", &self.bin_dir)
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("OPENCODE_CONFIG")
            .env_remove("OPENCODE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("failed to execute makakoo")
    }

    fn run_with_env(&self, args: &[&str], extra: &[(&str, &Path)]) -> Output {
        let mut c = self.cmd(args);
        for (k, v) in extra {
            c.env(k, v);
        }
        c.output().expect("failed to execute makakoo")
    }

    fn run_watchdog(&self) -> Output {
        Command::new("python3")
            .arg("-B")
            .arg(watchdog_script())
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("HOME", &self.home)
            .env("MAKAKOO_HOME", &self.makakoo_home)
            .env("HARVEY_HOME", &self.makakoo_home)
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin",
                    makakoo_bin().parent().unwrap().display()
                ),
            )
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("OPENCODE_CONFIG")
            .env_remove("OPENCODE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .output()
            .expect("failed to execute watchdog.py")
    }

    fn expected_memory_paths(&self) -> Vec<String> {
        vec![
            self.makakoo_home
                .join("data/auto-memory")
                .to_string_lossy()
                .to_string(),
            self.makakoo_home
                .join("data/Brain/journals")
                .to_string_lossy()
                .to_string(),
            self.makakoo_home
                .join("data/Brain/pages")
                .to_string_lossy()
                .to_string(),
        ]
    }

    fn expected_persists_after_disconnect(&self) -> Vec<String> {
        let mut out = self.expected_memory_paths();
        out.push(
            self.home
                .join(".local/state/makakoo/memory-infect.json")
                .to_string_lossy()
                .to_string(),
        );
        out
    }

    /// Snapshot the WHOLE sandbox (`HOME`, `MAKAKOO_HOME`, `outside`):
    /// every path, entry kind, Unix mode, and file content SHA-256.
    fn snapshot_whole(&self) -> BTreeMap<PathBuf, String> {
        let mut out = BTreeMap::new();
        for (prefix, root) in [
            ("home", self.home.as_path()),
            ("makakoo", self.makakoo_home.as_path()),
            ("outside", self.outside.as_path()),
        ] {
            for (rel, sig) in snapshot_tree_with_modes(root) {
                out.insert(PathBuf::from(prefix).join(rel), sig);
            }
        }
        out
    }
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Snapshot a directory tree recording kind, Unix permission mode, and content
/// SHA-256 (or symlink target) for every entry.
fn snapshot_tree_with_modes(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut out = BTreeMap::new();
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, String>) {
        let Ok(rd) = fs::read_dir(cur) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let rel = p.strip_prefix(base).unwrap().to_path_buf();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            let mode = meta.permissions().mode() & 0o7777;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&p).unwrap_or_default();
                out.insert(rel, format!("symlink:{mode:04o}:{}", target.display()));
            } else if meta.is_dir() {
                out.insert(rel, format!("dir:{mode:04o}"));
                walk(base, &p, out);
            } else if meta.file_type().is_file() {
                let data = fs::read(&p).unwrap();
                out.insert(rel, format!("file:{mode:04o}:{}", sha256_bytes(&data)));
            } else {
                out.insert(rel, format!("special:{mode:04o}"));
            }
        }
    }
    walk(root, root, &mut out);
    out
}

fn assert_ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "expected exit 0, got {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn json_str_vec(val: &Value) -> Vec<String> {
    val.as_array()
        .expect("expected JSON array")
        .iter()
        .map(|v| v.as_str().expect("expected JSON string").to_string())
        .collect()
}

fn documented_host_keys() -> BTreeSet<&'static str> {
    [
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
    .collect()
}

fn assert_verify_json_contract(parsed: &Value, expected_host_order: &[&str], expected_clean: bool) {
    let top_keys: BTreeSet<&str> = parsed
        .as_object()
        .expect("top-level JSON must be object")
        .keys()
        .map(String::as_str)
        .collect();
    let expected_top: BTreeSet<&str> = ["clean", "hosts", "mode", "schemaVersion"]
        .into_iter()
        .collect();
    assert_eq!(
        top_keys, expected_top,
        "unexpected top-level verify JSON keys"
    );
    assert_eq!(parsed["schemaVersion"].as_u64(), Some(1));
    assert_eq!(parsed["mode"].as_str(), Some("memory-only"));
    assert_eq!(parsed["clean"].as_bool(), Some(expected_clean));

    let hosts = parsed["hosts"].as_array().expect("hosts must be array");
    assert_eq!(hosts.len(), expected_host_order.len());
    let expected_keys = documented_host_keys();

    for (h, &expected_id) in hosts.iter().zip(expected_host_order.iter()) {
        let obj = h.as_object().expect("host item must be object");
        let actual_keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(
            actual_keys, expected_keys,
            "host {expected_id} emitted unexpected/missing keys: {obj:?}"
        );
        assert_eq!(h["host"].as_str(), Some(expected_id));
        let status = h["status"].as_str().expect("status must be string");
        assert!(
            matches!(
                status,
                "configured"
                    | "missing"
                    | "conflict"
                    | "not-owned"
                    | "revoked"
                    | "revoked-block-present"
                    | "refused"
            ),
            "unknown status {status}"
        );
        assert!(h["slotPath"].is_string());
        let fmt = h["format"].as_str().expect("format must be string");
        assert!(matches!(fmt, "markdown" | "opencode-json"));
        assert!(h["entry"].is_string());
        if expected_id == "opencode" {
            assert!(
                h["instructionFile"].is_string(),
                "opencode instructionFile must be string"
            );
        } else {
            assert!(
                h["instructionFile"].is_null(),
                "markdown host instructionFile must be null"
            );
        }
        assert!(h["upToDate"].is_boolean());
        assert_eq!(json_str_vec(&h["memoryPaths"]).len(), 3);
        assert_eq!(json_str_vec(&h["persistsAfterDisconnect"]).len(), 4);
        assert!(h["legacyBlockPresent"].is_boolean());
        let _ = json_str_vec(&h["residualWiring"]);
        assert!(h["reason"].is_null() || h["reason"].is_string());

        if status == "configured" {
            assert!(
                h["installedMemoryPaths"].is_array(),
                "configured host must report installedMemoryPaths array"
            );
            assert_eq!(json_str_vec(&h["installedMemoryPaths"]).len(), 3);
        } else {
            assert_eq!(h["upToDate"].as_bool(), Some(false));
            assert!(
                h["installedMemoryPaths"].is_null(),
                "non-configured host must report null installedMemoryPaths"
            );
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 1. Validate every requested ID before touching any slot
// ═══════════════════════════════════════════════════════════════════════════

const MEMORY_SLOTS: &[(&str, &str)] = &[
    ("claude", ".claude/CLAUDE.md"),
    ("gemini", ".gemini/GEMINI.md"),
    ("codex", ".codex/AGENTS.md"),
    ("opencode", ".config/opencode/opencode.json"),
    ("vibe", ".vibe/instructions.md"),
    ("cursor", ".cursor/rules.md"),
    ("qwen", ".qwen/QWEN.md"),
    ("pi", ".pi/AGENTS.md"),
    ("kimi", ".kimi/agents/makakoo/agent.yaml"),
    ("agy", ".config/future/GUIDE.md"),
];

fn registry_sandbox() -> Sandbox {
    let sb = Sandbox::new();
    assert_ok(&sb.run(&[
        "cli",
        "add",
        "agy",
        "--config-dir",
        ".config/future",
        "--bootstrap-file",
        "GUIDE.md",
        "--no-mcp",
        "--force",
    ]));

    sb
}

#[test]
fn cli_add_rejects_absolute_and_parent_config_dirs() {
    let sb = Sandbox::new();
    for dir in [sb.outside.to_str().unwrap(), ".config/../outside"] {
        let out = sb.run(&["cli", "add", "agy", "--config-dir", dir, "--force"]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--config-dir must be relative"));
    }
    assert!(!sb.makakoo_home.join("config/cli_hosts.json").exists());
}

#[test]
fn memory_refuses_escaping_custom_slots_per_host() {
    let sb = registry_sandbox();
    let outside = sb.outside.join("GUIDE.md");
    fs::write(&outside, "unchanged").unwrap();
    std::os::unix::fs::symlink(&sb.outside, sb.home.join(".link")).unwrap();
    let registry = serde_json::json!({"hosts": [
        {"name": "absolute", "bootstrap_path": outside},
        {"name": "parent", "bootstrap_path": "../outside/GUIDE.md"},
        {"name": "linked", "bootstrap_path": ".link/GUIDE.md"}
    ]});
    fs::write(
        sb.makakoo_home.join("config/cli_hosts.json"),
        registry.to_string(),
    )
    .unwrap();

    for cmd in ["infect", "uninfect"] {
        let out = sb.run(&[cmd, "--memory-only", "--host", "absolute,parent,linked"]);
        let report = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "{report}");
        assert_eq!(
            report.matches("refusing custom bootstrap path").count(),
            3,
            "{report}"
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "unchanged");
    }
}

#[test]
fn custom_registry_normalizes_before_filtering_and_deduplication() {
    let sb = registry_sandbox();
    let registry = serde_json::json!({"hosts": [
        {"name": "  Claude ", "bootstrap_path": ".bad/CLAUDE.md"},
        {"name": "  AgY ", "bootstrap_path": ".first/GUIDE.md"},
        {"name": "AGY", "bootstrap_path": ".second/GUIDE.md"},
        {"name": " ", "bootstrap_path": ".bad/EMPTY.md"}
    ]});
    fs::write(
        sb.makakoo_home.join("config/cli_hosts.json"),
        registry.to_string(),
    )
    .unwrap();
    let list: Value =
        serde_json::from_str(&assert_ok(&sb.run(&["cli", "list", "--json"]))).unwrap();
    assert_eq!(
        list,
        serde_json::json!([{"name":"agy","bootstrap_path":".first/GUIDE.md"}])
    );
}

#[test]
fn memory_registry_absence_and_read_only_preview() {
    let sb = registry_sandbox();
    let ids: Vec<_> = MEMORY_SLOTS.iter().map(|(id, _)| *id).collect();
    let all = ids.join(",");
    let install = ["infect", "--memory-only", "--host", &all];
    // Even an executable on PATH is not consent to create a configuration directory.
    for id in &ids {
        let bin = sb.bin_dir.join(id);
        fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let absent = sb.snapshot_whole();
    assert_ok(&sb.run(&install));
    assert_eq!(sb.snapshot_whole(), absent);

    for &(id, rel) in MEMORY_SLOTS {
        let config = if id == "kimi" {
            sb.home.join(".kimi")
        } else {
            sb.home.join(rel).parent().unwrap().to_path_buf()
        };
        fs::create_dir_all(config).unwrap();
    }
    let before = sb.snapshot_whole();
    let preview = sb.run(&[
        "infect",
        "--memory-only",
        "--host",
        &all,
        "--verify",
        "--json",
    ]);
    assert_eq!(preview.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_verify_json_contract(&report, &ids, false);
    for (host, &(id, rel)) in report["hosts"].as_array().unwrap().iter().zip(MEMORY_SLOTS) {
        assert_eq!(
            host["slotPath"],
            sb.home.join(rel).to_string_lossy().as_ref()
        );
        assert_eq!(host["status"], "missing", "{id}: {host}");
    }
    let dry = sb.run(&["infect", "--memory-only", "--host", &all, "--dry-run"]);
    assert!(!assert_ok(&dry).contains("absent"));
    assert_eq!(sb.snapshot_whole(), before);
}

#[test]
fn memory_registry_install_verify_repeat_and_undo() {
    let sb = registry_sandbox();
    let ids: Vec<_> = MEMORY_SLOTS.iter().map(|(id, _)| *id).collect();
    let all = ids.join(",");
    let install = ["infect", "--memory-only", "--host", &all];
    let verify = [
        "infect",
        "--memory-only",
        "--host",
        &all,
        "--verify",
        "--json",
    ];
    for (_, rel) in MEMORY_SLOTS {
        let path = sb.home.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    for existing in [true, false] {
        let mut previous = Vec::new();
        for &(host, rel) in MEMORY_SLOTS {
            let path = sb.home.join(rel);
            if existing {
                let content = match host {
                    "opencode" => "{ \"theme\": \"dark\" }\n",
                    "kimi" => "# keep comment\nversion: 1\nagent:\n  model: user-model\n  system_prompt_args:\n    ROLE_ADDITIONAL: |-\n      My role\n",
                    "agy" => "# custom rules",
                    _ => "# pre-existing\r\nNo final newline",
                };
                fs::write(&path, content).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            previous.push(fs::read(path).ok());
        }

        let preview = sb.snapshot_whole();
        let before = sb.run(&verify);
        assert_eq!(before.status.code(), Some(1));
        let v: Value = serde_json::from_slice(&before.stdout).unwrap();
        assert_verify_json_contract(&v, &ids, false);
        assert_eq!(sb.snapshot_whole(), preview);
        assert_ok(&sb.run(&install));
        let installed = sb.snapshot_whole();
        let verified = sb.run(&verify);
        assert_ok(&verified);
        let v: Value = serde_json::from_slice(&verified.stdout).unwrap();
        assert_verify_json_contract(&v, &ids, true);
        for (i, &(id, rel)) in MEMORY_SLOTS.iter().enumerate() {
            let path = sb.home.join(rel);
            let host = &v["hosts"][i];
            assert_eq!(host["slotPath"], path.to_string_lossy().as_ref());
            assert_eq!(host["status"], "configured", "{id}");
            assert_eq!(host["upToDate"], true, "{id}");
            if id != "opencode" {
                assert_eq!(host["entry"], "block:makakoo:infect-memory");
                let raw = fs::read_to_string(path).unwrap();
                assert_eq!(raw.matches("makakoo:infect-memory START").count(), 1);
                if id == "kimi" {
                    let yaml: serde_yaml_ng::Value = serde_yaml_ng::from_str(&raw).unwrap();
                    let role = yaml["agent"]["system_prompt_args"]["ROLE_ADDITIONAL"]
                        .as_str()
                        .unwrap();
                    assert!(role.contains("makakoo:infect-memory START"));
                    if previous[i].is_some() {
                        assert!(role.contains("My role"));
                        assert_eq!(yaml["agent"]["model"], "user-model");
                    }
                }
            }
        }
        assert_ok(&sb.run(&install));
        assert_eq!(
            sb.snapshot_whole(),
            installed,
            "second install must be a no-op"
        );
        for (i, &(id, rel)) in MEMORY_SLOTS.iter().enumerate() {
            assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", id]));
            assert_eq!(fs::read(sb.home.join(rel)).ok(), previous[i], "{id}");
        }
        assert!(!sb.home.join("AGENTS.md").exists());
    }
}

#[test]
fn codex_home_override_is_used_for_missing_install_verify_and_undo() {
    let sb = Sandbox::new();
    let dir = sb.outside.join("my-codex");
    let path = dir.join("AGENTS.md");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    let run = |args: &[&str]| sb.run_with_env(args, &[("CODEX_HOME", &dir)]);
    let verify = [
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "codex",
    ];
    for status in ["missing", "configured"] {
        let out = run(&verify);
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_verify_json_contract(&v, &["codex"], status == "configured");
        assert_eq!(v["hosts"][0]["slotPath"], path.to_string_lossy().as_ref());
        assert_eq!(v["hosts"][0]["status"], status);
        assert_ok(&run(&["infect", "--memory-only", "--host", "codex"]));
    }
    assert!(path.exists());
    assert!(!sb.home.join("AGENTS.md").exists());
    assert!(!sb.home.join(".codex/AGENTS.md").exists());
    assert_ok(&run(&["uninfect", "--memory-only", "--host", "codex"]));
    assert!(!path.exists());
}

#[test]
fn registry_refuses_unknown_hosts_before_touching_files() {
    let sb = Sandbox::new();
    for h in FIXTURE_HOSTS {
        fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
        fs::write(h.slot_path(&sb.home), h.initial_content).unwrap();
    }
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    for extra in [".cursor", ".vibe", ".qwen", ".pi", ".kimi/agents/makakoo"] {
        fs::create_dir_all(sb.home.join(extra)).unwrap();
    }

    let before = sb.snapshot_whole();

    let invalid_invocations: &[&[&str]] = &[
        &["infect", "--memory-only", "--host", "copilot"],
        &["infect", "--memory-only", "--host", "opencode2"],
        &["infect", "--memory-only", "--host", "claude-code"],
        &["infect", "--memory-only", "--host", "all"],
        &["infect", "--memory-only", "--host", ""],
        &[
            "infect",
            "--memory-only",
            "--host",
            "claude",
            "--host",
            "unregistered",
        ],
        &["infect", "--memory-only", "--host", "claude,copilot"],
        &[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            "unregistered",
        ],
        &[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            "claude",
            "--host",
            "copilot",
        ],
        &["uninfect", "--memory-only", "--host", "unregistered"],
        &["uninfect", "--memory-only", "--host", "claude,copilot"],
    ];

    for argv in invalid_invocations {
        let out = sb.run(argv);
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {:?}", argv);
        assert!(
            out.stdout.is_empty(),
            "refused --host invocation {:?} must not emit stdout",
            argv
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unsupported --host") && stderr.contains("makakoo cli list"),
            "expected clear supported-host error for {:?}, got: {stderr}",
            argv
        );
    }

    assert_eq!(
        sb.snapshot_whole(),
        before,
        "unsupported --host must never modify HOME, MAKAKOO_HOME, or outside"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. Exact target resolution + OpenCode precedence (fresh sandbox per case)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn exact_target_resolution_and_opencode_precedence_with_fresh_sandboxes() {
    // 1. Default targets for the three representative slots + OpenCode real instruction file.
    let sb = Sandbox::new();
    for h in FIXTURE_HOSTS {
        fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
    }
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    let unselected_codex_agents = sb.home.join(".codex/AGENTS.md");
    fs::write(&unselected_codex_agents, "# Unselected Codex slot\n").unwrap();

    assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--host",
        "claude",
        "--host",
        "gemini",
        "--host",
        "opencode",
    ]));

    let v_out = assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "claude",
        "--host",
        "gemini",
        "--host",
        "opencode",
    ]));
    let v_json: Value = serde_json::from_str(&v_out).unwrap();
    assert_verify_json_contract(&v_json, &["claude", "gemini", "opencode"], true);

    // OpenCode's `instructions` entry MUST be an existing absolute file path with ZERO persona!
    let oc_slot = sb.home.join(".config/opencode/opencode.json");
    let oc_doc: Value = serde_json::from_str(&fs::read_to_string(&oc_slot).unwrap()).unwrap();
    let instr_arr = oc_doc["instructions"].as_array().unwrap();
    assert_eq!(instr_arr.len(), 1);
    let instr_entry = instr_arr[0].as_str().unwrap();
    let instr_path = PathBuf::from(instr_entry);
    assert!(
        instr_path.is_absolute(),
        "OpenCode instructions entry must be absolute path: {instr_entry}"
    );
    assert!(
        instr_path.is_file(),
        "OpenCode instructions entry must point to an existing file: {instr_entry}"
    );
    assert_eq!(
        instr_path,
        sb.makakoo_home.join("bootstrap/memory-instructions.md")
    );
    let instr_body = fs::read_to_string(&instr_path).unwrap();
    let lower = instr_body.to_ascii_lowercase();
    assert!(
        !lower.contains("harvey") && !lower.contains("sycophancy") && !lower.contains("sebastian"),
        "persona leaked into OpenCode instruction file:\n{instr_body}"
    );
    assert!(instr_body.contains(
        &sb.makakoo_home
            .join("data/auto-memory/MEMORY.md")
            .display()
            .to_string()
    ));
    assert_eq!(
        fs::read_to_string(&unselected_codex_agents).unwrap(),
        "# Unselected Codex slot\n"
    );

    // 2. OpenCode precedence (Triage #9): FRESH sandbox per tier, snapshotting ALL
    //    non-selected candidate files (content + mode) before and after each case!
    for tier in 0..4 {
        let sb = Sandbox::new();
        let oc_cfg_dir = sb.home.join("oc-cfg-dir");
        let oc_cfg_file = oc_cfg_dir.join("explicit.json");
        let oc_home = sb.home.join("oc-home-dir");
        let oc_home_file = oc_home.join("opencode.json");
        let xdg_dir = sb.home.join("oc-xdg-dir");
        let xdg_file = xdg_dir.join("opencode/opencode.json");
        let default_file = sb.home.join(".config/opencode/opencode.json");

        for (p, body) in [
            (&oc_cfg_file, "{\"theme\":\"cfg\"}\n"),
            (&oc_home_file, "{\"theme\":\"home\"}\n"),
            (&xdg_file, "{\"theme\":\"xdg\"}\n"),
            (&default_file, "{\"theme\":\"default\"}\n"),
        ] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let (env_vars, winning_path): (Vec<(&str, &Path)>, PathBuf) = match tier {
            0 => (
                vec![
                    ("OPENCODE_CONFIG", oc_cfg_file.as_path()),
                    ("OPENCODE_HOME", oc_home.as_path()),
                    ("XDG_CONFIG_HOME", xdg_dir.as_path()),
                ],
                oc_cfg_file.clone(),
            ),
            1 => (
                vec![
                    ("OPENCODE_HOME", oc_home.as_path()),
                    ("XDG_CONFIG_HOME", xdg_dir.as_path()),
                ],
                oc_home_file.clone(),
            ),
            2 => (
                vec![("XDG_CONFIG_HOME", xdg_dir.as_path())],
                xdg_file.clone(),
            ),
            _ => (vec![], default_file.clone()),
        };

        let all_candidates = [&oc_cfg_file, &oc_home_file, &xdg_file, &default_file];
        let before_non_selected: Vec<(PathBuf, Vec<u8>, u32)> = all_candidates
            .iter()
            .filter(|&&p| p != &winning_path)
            .map(|&p| {
                (
                    p.clone(),
                    fs::read(p).unwrap(),
                    fs::metadata(p).unwrap().permissions().mode() & 0o777,
                )
            })
            .collect();

        assert_ok(&sb.run_with_env(
            &["infect", "--memory-only", "--host", "opencode"],
            &env_vars,
        ));

        // Verify ONLY the winning path was written with an existing absolute file path.
        let win_doc: Value =
            serde_json::from_str(&fs::read_to_string(&winning_path).unwrap()).unwrap();
        let expected_instr = sb
            .makakoo_home
            .join("bootstrap/memory-instructions.md")
            .to_string_lossy()
            .to_string();
        assert_eq!(
            win_doc["instructions"],
            serde_json::json!([expected_instr]),
            "tier {tier}: winning path {} must contain exact instruction file path",
            winning_path.display()
        );
        assert!(Path::new(&expected_instr).is_file());

        // Every non-selected candidate MUST remain byte- and mode-identical.
        for (p, bytes_before, mode_before) in &before_non_selected {
            assert_eq!(
                &fs::read(p).unwrap(),
                bytes_before,
                "tier {tier}: non-selected OpenCode candidate {} was modified",
                p.display()
            );
            assert_eq!(
                fs::metadata(p).unwrap().permissions().mode() & 0o777,
                *mode_before,
                "tier {tier}: non-selected OpenCode candidate {} mode changed",
                p.display()
            );
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 3. Matrix — Whole-sandbox isolation (Triage #9: HOME + MAKAKOO_HOME + outside)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_isolation_whole_sandbox_snapshot() {
    for target in FIXTURE_HOSTS {
        let sb = Sandbox::new();

        for h in FIXTURE_HOSTS {
            fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
            fs::write(h.slot_path(&sb.home), h.initial_content).unwrap();
        }
        fs::create_dir_all(sb.home.join(".codex")).unwrap();
        let unrelated_files: Vec<(PathBuf, &[u8])> = vec![
            (sb.home.join("AGENTS.md"), b"# Codex User Rules\n"),
            (sb.home.join(".codex/AGENTS.md"), b"# Sentinel codex\n"),
            (sb.home.join(".codex/config.toml"), b"model = \"gpt-5\"\n"),
            (sb.home.join(".codex/instructions.md"), b"# Legacy orphan\n"),
            (sb.home.join(".claude.json"), b"{\"mcpServers\":{}}\n"),
            (
                sb.home.join(".claude/hooks/user-hook.js"),
                b"// user hook\n",
            ),
            (sb.home.join(".gemini/settings.json"), b"{}\n"),
            (sb.home.join(".cursor/rules.md"), b"# Cursor rules\n"),
            (sb.home.join(".vibe/instructions.md"), b"# Vibe rules\n"),
            (sb.outside.join("sentinel.txt"), b"outside untouched\n"),
        ];
        for (p, content) in &unrelated_files {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }

        let before = sb.snapshot_whole();

        let stdout = assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert!(
            stdout.contains(target.id) && stdout.contains("installed"),
            "host {}: expected installed summary, got:\n{stdout}",
            target.id
        );

        let after = sb.snapshot_whole();

        // Compute EVERY path that was added, removed, or modified across HOME, MAKAKOO_HOME, outside.
        let mut changed: BTreeSet<PathBuf> = BTreeSet::new();
        for (k, v) in &after {
            if before.get(k) != Some(v) {
                changed.insert(k.clone());
            }
        }
        for k in before.keys() {
            if !after.contains_key(k) {
                changed.insert(k.clone());
            }
        }

        // Exact allowlist of paths permitted to change when infecting `target`.
        let mut allowed: BTreeSet<PathBuf> = [
            PathBuf::from("home").join(target.slot_rel),
            PathBuf::from("home/.local"),
            PathBuf::from("home/.local/state"),
            PathBuf::from("home/.local/state/makakoo"),
            PathBuf::from("home/.local/state/makakoo/memory-infect.json"),
            PathBuf::from("home/.local/state/agent-config-locks"),
        ]
        .into_iter()
        .collect();
        if target.is_opencode() {
            allowed.insert(PathBuf::from("makakoo/bootstrap"));
            allowed.insert(PathBuf::from("makakoo/bootstrap/memory-instructions.md"));
        }

        let unexpected: Vec<&PathBuf> = changed.difference(&allowed).collect();
        assert!(
            unexpected.is_empty(),
            "host {}: infecting {} mutated unexpected sandbox paths: {:?}",
            target.id,
            target.id,
            unexpected
        );

        let target_text = fs::read_to_string(target.slot_path(&sb.home)).unwrap();
        assert!(target.contains_memory_entry(&target_text, &sb.makakoo_home));
        assert!(!target.contains_legacy_marker(&target_text));
        assert!(!target_text.to_ascii_lowercase().contains("harvey"));
        assert!(!target_text.contains("/Users/sebastian"));
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. Matrix — Conflict (table-driven over supported hosts)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_conflict() {
    for target in FIXTURE_HOSTS {
        let sb = Sandbox::new();
        fs::create_dir_all(target.presence_path(&sb.home)).unwrap();
        let slot = target.slot_path(&sb.home);
        fs::write(&slot, target.initial_content).unwrap();

        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));

        let installed = fs::read_to_string(&slot).unwrap();
        let tampered = target.tamper_owned_block(&installed);
        fs::write(&slot, &tampered).unwrap();
        let tampered_bytes = fs::read(&slot).unwrap();

        // 1. Verify reports conflict and writes nothing anywhere.
        let before_v = sb.snapshot_whole();
        let v_out = sb.run(&[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            target.id,
        ]);
        assert_eq!(v_out.status.code(), Some(1), "host {}", target.id);
        let v_json: Value = serde_json::from_slice(&v_out.stdout).unwrap();
        assert_verify_json_contract(&v_json, &[target.id], false);
        assert_eq!(v_json["hosts"][0]["status"], "conflict");
        assert_eq!(sb.snapshot_whole(), before_v);

        // 2. Re-infect reports conflict and writes nothing.
        let i_out = sb.run(&["infect", "--memory-only", "--host", target.id]);
        assert_eq!(i_out.status.code(), Some(1), "host {}", target.id);
        assert!(String::from_utf8_lossy(&i_out.stdout).contains("conflict"));
        assert_eq!(fs::read(&slot).unwrap(), tampered_bytes);

        // 3. Uninfect reports conflict, writes nothing, and STILL records durable revocation.
        let u_out = sb.run(&["uninfect", "--memory-only", "--host", target.id]);
        assert_eq!(u_out.status.code(), Some(1), "host {}", target.id);
        assert!(String::from_utf8_lossy(&u_out.stdout).contains("conflict"));
        assert_eq!(fs::read(&slot).unwrap(), tampered_bytes);

        let state: Value = serde_json::from_str(
            &fs::read_to_string(sb.home.join(".local/state/makakoo/memory-infect.json")).unwrap(),
        )
        .unwrap();
        assert!(state["revocations"].get(target.id).is_some());
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. Matrix — Repair (repair-only + watchdog + global; Triage #2 & #3)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_repair() {
    assert!(watchdog_script().is_file());

    for (idx, target) in FIXTURE_HOSTS.iter().enumerate() {
        let revoked_host = FIXTURE_HOSTS[(idx + 1) % FIXTURE_HOSTS.len()];
        let never_infected = FIXTURE_HOSTS[(idx + 2) % FIXTURE_HOSTS.len()];

        let sb = Sandbox::new();
        for h in FIXTURE_HOSTS {
            fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
        }
        fs::create_dir_all(sb.makakoo_home.join("data/auto-memory")).unwrap();

        let target_slot = target.slot_path(&sb.home);
        let never_slot = never_infected.slot_path(&sb.home);
        fs::write(&target_slot, target.initial_content).unwrap();
        fs::write(&never_slot, never_infected.initial_content).unwrap();

        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", revoked_host.id]));
        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", revoked_host.id]));
        assert!(!revoked_host.slot_path(&sb.home).exists());
        let never_before = fs::read(&never_slot).unwrap();

        // (A) Strip owned entry from existing target slot ->
        //     repair-only (`--memory-only --repair --host X`) restores it.
        fs::write(&target_slot, target.initial_content).unwrap();
        assert_ok(&sb.run(&["infect", "--memory-only", "--repair", "--host", target.id]));
        let restored_a = fs::read_to_string(&target_slot).unwrap();
        assert!(target.contains_memory_entry(&restored_a, &sb.makakoo_home));
        assert!(!revoked_host.slot_path(&sb.home).exists());
        assert_eq!(fs::read(&never_slot).unwrap(), never_before);

        // (B) Strip owned entry again -> watchdog heals ONLY `target` via
        //     `--memory-only --repair`, NEVER touching revoked or never-infected hosts.
        fs::write(&target_slot, target.initial_content).unwrap();
        let wd_out = sb.run_watchdog();
        assert_eq!(
            wd_out.status.code(),
            Some(0),
            "host {}: watchdog failed to repair stripped block\nstdout: {}\nstderr: {}",
            target.id,
            String::from_utf8_lossy(&wd_out.stdout),
            String::from_utf8_lossy(&wd_out.stderr)
        );
        let restored_b = fs::read_to_string(&target_slot).unwrap();
        assert!(target.contains_memory_entry(&restored_b, &sb.makakoo_home));
        assert!(!target.contains_legacy_marker(&restored_b));
        assert!(!revoked_host.slot_path(&sb.home).exists());
        assert_eq!(fs::read(&never_slot).unwrap(), never_before);
        assert!(!sb.makakoo_home.join("bootstrap/global.md").exists());

        // (C) Delete target slot file completely -> repair-only & watchdog NEVER recreate files (Triage #2)!
        fs::remove_file(&target_slot).unwrap();
        let rep_deleted = sb.run(&["infect", "--memory-only", "--repair", "--host", target.id]);
        assert_eq!(rep_deleted.status.code(), Some(1));
        assert!(
            !target_slot.exists(),
            "host {}: repair-only MUST NEVER create a missing file",
            target.id
        );
        let wd_deleted = sb.run_watchdog();
        assert_eq!(wd_deleted.status.code(), Some(1));
        assert!(
            !target_slot.exists(),
            "host {}: watchdog MUST NEVER recreate a deleted slot file",
            target.id
        );

        // Restore slot and re-infect explicitly so we can test (D) and (E).
        fs::write(&target_slot, target.initial_content).unwrap();
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));

        // (D) Damaged/user-edited owned block -> watchdog does NOT overwrite (exits 1).
        let after_inf = fs::read_to_string(&target_slot).unwrap();
        let tampered = target.tamper_owned_block(&after_inf);
        fs::write(&target_slot, &tampered).unwrap();
        let wd_conflict = sb.run_watchdog();
        assert_eq!(wd_conflict.status.code(), Some(1));
        assert_eq!(fs::read_to_string(&target_slot).unwrap(), tampered);
        assert!(!revoked_host.slot_path(&sb.home).exists());
        assert_eq!(fs::read(&never_slot).unwrap(), never_before);

        // (E) Global infect (`makakoo infect --global`) NEVER writes memory/bootstrap
        //     content to the revoked host.
        let _global = sb.run(&["infect", "--global"]);
        let revoked_slot = revoked_host.slot_path(&sb.home);
        if revoked_slot.exists() {
            assert!(revoked_host.is_opencode());
            let oc_text = fs::read_to_string(&revoked_slot).unwrap();
            assert!(!revoked_host.contains_legacy_marker(&oc_text));
            let parsed: Value = serde_json::from_str(&oc_text).unwrap();
            assert!(parsed.get("instructions").is_none());
        }
    }
}

#[test]
fn watchdog_never_infers_global_consent_from_bootstrap_file_or_pending_op() {
    // Triage #3 (Codex P1-3):
    // 1. Leftover `bootstrap/global.md` + all scoped hosts revoked -> watchdog
    //    MUST NOT run `infect --global` on never-infected hosts.
    for revoked_host in FIXTURE_HOSTS {
        let sb = Sandbox::new();
        for h in FIXTURE_HOSTS {
            fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
        }
        for h in FIXTURE_HOSTS {
            if h.id != revoked_host.id {
                fs::write(h.slot_path(&sb.home), h.initial_content).unwrap();
            }
        }
        // Plant leftover `bootstrap/global.md` — proves NOTHING about consent!
        let leftover_global = sb.makakoo_home.join("bootstrap/global.md");
        fs::create_dir_all(leftover_global.parent().unwrap()).unwrap();
        fs::write(&leftover_global, "# Leftover global bootstrap\n").unwrap();

        assert_ok(&sb.run(&["infect", "--memory-only", "--host", revoked_host.id]));
        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", revoked_host.id]));

        let before = sb.snapshot_whole();
        let wd_out = sb.run_watchdog();
        assert_eq!(
            wd_out.status.code(),
            Some(0),
            "revoked {}: expected clean watchdog no-op\nstdout: {}\nstderr: {}",
            revoked_host.id,
            String::from_utf8_lossy(&wd_out.stdout),
            String::from_utf8_lossy(&wd_out.stderr)
        );
        assert_eq!(
            sb.snapshot_whole(),
            before,
            "revoked {}: watchdog mutated sandbox despite leftover bootstrap/global.md",
            revoked_host.id
        );
    }

    // 2. Explicit global user: `cursor` has an existing global-infect block that
    //    drifted (`bootstrap-stale`), while `claude` was never infected and
    //    `gemini` was revoked -> watchdog refreshes ONLY `cursor`, leaving
    //    `claude` and `gemini` byte-identical!
    let sb = Sandbox::new();
    for d in [".cursor", ".claude", ".gemini"] {
        fs::create_dir_all(sb.home.join(d)).unwrap();
    }
    let claude_md = sb.home.join(".claude/CLAUDE.md");
    fs::write(&claude_md, "# Never infected claude\n").unwrap();
    assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", "gemini"]));

    // Explicitly install global bootstrap on cursor only, then drift cursor's block.
    let _ = sb.run(&["infect", "--global", "--target", "cursor"]);
    let cursor_rules = sb.home.join(".cursor/rules.md");
    assert!(fs::read_to_string(&cursor_rules)
        .unwrap()
        .contains("harvey:infect-global"));
    fs::write(
        &cursor_rules,
        "<!-- harvey:infect-global START v12 -->\nstale drifted body\n<!-- harvey:infect-global END -->\n",
    )
    .unwrap();

    let wd_global = sb.run_watchdog();
    assert_eq!(
        wd_global.status.code(),
        Some(0),
        "watchdog failed to refresh drifted existing global block\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&wd_global.stdout),
        String::from_utf8_lossy(&wd_global.stderr)
    );
    let cursor_after = fs::read_to_string(&cursor_rules).unwrap();
    assert!(
        !cursor_after.contains("stale drifted body")
            && cursor_after.contains("harvey:infect-global"),
        "cursor's existing global block must be refreshed:\n{cursor_after}"
    );
    assert_eq!(
        fs::read_to_string(&claude_md).unwrap(),
        "# Never infected claude\n",
        "never-infected host must remain byte-identical"
    );
    assert!(
        !sb.home.join(".gemini/GEMINI.md").exists(),
        "revoked host must never be touched by global watchdog repair"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 6. Matrix — Undo (byte-exact untouched + byte-exact edited elsewhere)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_undo_byte_exact() {
    for target in FIXTURE_HOSTS {
        let sb = Sandbox::new();
        fs::create_dir_all(target.presence_path(&sb.home)).unwrap();
        let slot = target.slot_path(&sb.home);

        let auto_mem = sb.makakoo_home.join("data/auto-memory/MEMORY.md");
        let journal = sb.makakoo_home.join("data/Brain/journals/2026_12_03.md");
        let page = sb.makakoo_home.join("data/Brain/pages/architecture.md");
        for (p, body) in [
            (&auto_mem, "# Auto Memory Index\n"),
            (&journal, "- [[CW-4.2]] journal entry\n"),
            (&page, "# Architecture Page\n"),
        ] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }

        // (A) Pre-existing quirky file with custom mode 0o640 -> mode preserved right
        //     after infect AND after undo; bytes round-trip byte-for-byte.
        fs::write(&slot, target.quirky_content).unwrap();
        fs::set_permissions(&slot, fs::Permissions::from_mode(0o640)).unwrap();

        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert_eq!(
            fs::metadata(&slot).unwrap().permissions().mode() & 0o777,
            0o640,
            "host {}: file mode must be preserved immediately after infect",
            target.id
        );
        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", target.id]));
        assert_eq!(fs::read(&slot).unwrap(), target.quirky_content);
        assert_eq!(
            fs::metadata(&slot).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // (B) Newly created file -> unlinked cleanly on untouched undo.
        fs::remove_file(&slot).unwrap();
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert!(slot.is_file());
        if target.is_opencode() {
            assert!(sb
                .makakoo_home
                .join("bootstrap/memory-instructions.md")
                .is_file());
        }
        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", target.id]));
        assert!(!slot.exists());
        if target.is_opencode() {
            assert!(!sb
                .makakoo_home
                .join("bootstrap/memory-instructions.md")
                .exists());
        }

        // (C) User edits elsewhere in the file after infect -> BYTE-EXACT preservation
        //     outside the removed entry (Triage #9: including OpenCode JSON formatting!).
        let base_str = if target.is_opencode() {
            "{\n    \"z_custom\":   42,\n    \"theme\": \"dark\",\n    \"instructions\": [\n        \"local-guide.md\"\n    ]\n}\n"
        } else {
            std::str::from_utf8(target.initial_content).unwrap()
        };
        fs::write(&slot, base_str).unwrap();
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        let after_infect = fs::read_to_string(&slot).unwrap();
        let with_user_edit = target.edit_elsewhere(&after_infect);
        fs::write(&slot, &with_user_edit).unwrap();

        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", target.id]));
        let restored = fs::read_to_string(&slot).unwrap();
        let expected_exact = if target.is_opencode() {
            base_str.replace("\"dark\"", "\"solarized\"")
        } else {
            format!("{base_str}# User footer added after infect\n")
        };
        assert_eq!(
            restored, expected_exact,
            "host {}: edited-elsewhere undo must be byte-exact outside removed entry",
            target.id
        );

        // (D) Saved memory files persist untouched after disconnect.
        assert_eq!(
            fs::read_to_string(&auto_mem).unwrap(),
            "# Auto Memory Index\n"
        );
        assert_eq!(
            fs::read_to_string(&journal).unwrap(),
            "- [[CW-4.2]] journal entry\n"
        );
        assert_eq!(fs::read_to_string(&page).unwrap(), "# Architecture Page\n");
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 7. Triage #1–#8 targeted E2E regression proofs
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn triage_1_opencode_create_user_adds_key_relocate_makakoo_home_disconnect_preserves_key_byte_exact(
) {
    let sb = Sandbox::new();
    let oc_dir = sb.home.join(".config/opencode");
    fs::create_dir_all(&oc_dir).unwrap();
    let oc_json = oc_dir.join("opencode.json");
    assert!(!oc_json.exists());

    // 1. Infect creates opencode.json.
    assert_ok(&sb.run(&["infect", "--memory-only", "--host", "opencode"]));
    assert!(oc_json.is_file());

    // 2. User adds a provider setting key to the created file.
    let created = fs::read_to_string(&oc_json).unwrap();
    let with_provider = created.replacen(
        "\n}\n",
        ",\n  \"provider\": {\n    \"openai\": { \"apiKey\": \"sk-keep-me\" }\n  }\n}\n",
        1,
    );
    fs::write(&oc_json, &with_provider).unwrap();

    // 3. Re-infect after moving MAKAKOO_HOME (pointer update must NOT re-baseline created_file!).
    let mh2 = sb.outside.join("makakoo-relocated");
    fs::create_dir_all(&mh2).unwrap();
    let upd_out = assert_ok(&sb.run_with_env(
        &["infect", "--memory-only", "--host", "opencode"],
        &[("MAKAKOO_HOME", &mh2), ("HARVEY_HOME", &mh2)],
    ));
    assert!(upd_out.contains("updated"), "expected update:\n{upd_out}");
    assert!(mh2.join("bootstrap/memory-instructions.md").is_file());

    // 4. Disconnect: opencode.json MUST survive with user's key byte-exact!
    assert_ok(&sb.run_with_env(
        &["uninfect", "--memory-only", "--host", "opencode"],
        &[("MAKAKOO_HOME", &mh2), ("HARVEY_HOME", &mh2)],
    ));
    assert!(
        oc_json.is_file(),
        "Triage #1: disconnect deleted user's opencode.json!"
    );
    assert_eq!(
        fs::read_to_string(&oc_json).unwrap(),
        "{\n  \"provider\": {\n    \"openai\": { \"apiKey\": \"sk-keep-me\" }\n  }\n}\n",
        "Triage #1: user's provider key must survive byte-exact"
    );
    // Generated instruction files cleaned up since no host references them.
    assert!(!mh2.join("bootstrap/memory-instructions.md").exists());
    assert!(!sb
        .makakoo_home
        .join("bootstrap/memory-instructions.md")
        .exists());
}

#[test]
fn triage_2_repair_only_checks_exact_ledger_never_grants_or_clears_revocation() {
    let sb = Sandbox::new();
    let dir_a = sb.home.join("claude-a");
    let dir_b = sb.home.join("claude-b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::write(dir_a.join("CLAUDE.md"), "# A\n").unwrap();
    fs::write(dir_b.join("CLAUDE.md"), "# B\n").unwrap();

    // Authorize Claude strictly in dir A.
    assert_ok(&sb.run_with_env(
        &["infect", "--memory-only", "--host", "claude"],
        &[("CLAUDE_CONFIG_DIR", &dir_a)],
    ));

    // Repair with CLAUDE_CONFIG_DIR=B (no ledger row for B) MUST refuse and not touch B!
    let rep_b = sb.run_with_env(
        &["infect", "--memory-only", "--repair", "--host", "claude"],
        &[("CLAUDE_CONFIG_DIR", &dir_b)],
    );
    assert_eq!(rep_b.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(dir_b.join("CLAUDE.md")).unwrap(),
        "# B\n"
    );

    // Revoke Claude, then run repair in dir A -> MUST refuse and keep revocation intact!
    assert_ok(&sb.run_with_env(
        &["uninfect", "--memory-only", "--host", "claude"],
        &[("CLAUDE_CONFIG_DIR", &dir_a)],
    ));
    let rep_rev = sb.run_with_env(
        &["infect", "--memory-only", "--repair", "--host", "claude"],
        &[("CLAUDE_CONFIG_DIR", &dir_a)],
    );
    assert_eq!(rep_rev.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(dir_a.join("CLAUDE.md")).unwrap(),
        "# A\n"
    );
    let state: Value = serde_json::from_str(
        &fs::read_to_string(sb.home.join(".local/state/makakoo/memory-infect.json")).unwrap(),
    )
    .unwrap();
    assert!(state["revocations"].get("claude").is_some());
}

#[test]
fn triage_4_disconnect_reconciles_every_recorded_destination_and_reports_uncleanable_path() {
    let sb = Sandbox::new();
    let dir_a = sb.home.join("claude-override-a");
    fs::create_dir_all(&dir_a).unwrap();
    let slot_a = dir_a.join("CLAUDE.md");
    fs::write(&slot_a, "# Override A\n").unwrap();

    // 1. Connect Claude with CLAUDE_CONFIG_DIR=A, then disconnect with CLAUDE_CONFIG_DIR UNSET!
    assert_ok(&sb.run_with_env(
        &["infect", "--memory-only", "--host", "claude"],
        &[("CLAUDE_CONFIG_DIR", &dir_a)],
    ));
    assert!(fs::read_to_string(&slot_a)
        .unwrap()
        .contains("makakoo:infect-memory"));

    let u_out = assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", "claude"]));
    assert!(
        u_out.contains(&slot_a.to_string_lossy().to_string()) && u_out.contains("removed"),
        "disconnect must report exact recorded path A as removed:\n{u_out}"
    );
    assert!(!u_out.contains("already-absent"));
    assert_eq!(
        fs::read_to_string(&slot_a).unwrap(),
        "# Override A\n",
        "override A must be cleaned byte-exact even when CLAUDE_CONFIG_DIR is unset"
    );

    // 2. Connect with CLAUDE_CONFIG_DIR=A, tamper A/CLAUDE.md, then disconnect with override unset ->
    //    must report exact path A and `conflict`, NEVER `already-absent`!
    assert_ok(&sb.run_with_env(
        &["infect", "--memory-only", "--host", "claude"],
        &[("CLAUDE_CONFIG_DIR", &dir_a)],
    ));
    let tampered = fs::read_to_string(&slot_a)
        .unwrap()
        .replace("Cross-session shared memory", "USER EDITED OVERRIDE");
    fs::write(&slot_a, &tampered).unwrap();

    let u_conflict = sb.run(&["uninfect", "--memory-only", "--host", "claude"]);
    assert_eq!(u_conflict.status.code(), Some(1));
    let u_conflict_out = String::from_utf8_lossy(&u_conflict.stdout);
    assert!(
        u_conflict_out.contains(&slot_a.to_string_lossy().to_string())
            && u_conflict_out.contains("conflict")
            && !u_conflict_out.contains("already-absent"),
        "uncleanable recorded destination must report exact path and conflict, never already-absent:\n{u_conflict_out}"
    );
    assert_eq!(fs::read_to_string(&slot_a).unwrap(), tampered);

    // 3. Replace recorded destination with a symlink -> disconnect with override unset reports
    //    exact path A and `refused`, NEVER `already-absent`!
    let target_elsewhere = sb.outside.join("elsewhere.md");
    fs::write(&target_elsewhere, "keep\n").unwrap();
    fs::remove_file(&slot_a).unwrap();
    std::os::unix::fs::symlink(&target_elsewhere, &slot_a).unwrap();

    let u_refused = sb.run(&["uninfect", "--memory-only", "--host", "claude"]);
    assert_eq!(u_refused.status.code(), Some(1));
    let u_refused_out = String::from_utf8_lossy(&u_refused.stdout);
    assert!(
        u_refused_out.contains(&slot_a.to_string_lossy().to_string())
            && u_refused_out.contains("refused")
            && !u_refused_out.contains("already-absent"),
        "symlinked recorded destination must report exact path and refused:\n{u_refused_out}"
    );
    assert_eq!(fs::read_to_string(&target_elsewhere).unwrap(), "keep\n");
}

#[test]
fn triage_5_shared_destination_refuses_symlink_and_other_host_recorded_path() {
    // 1. ~/AGENTS.md -> ~/.claude/CLAUDE.md: connecting Claude MUST refuse!
    let sb = Sandbox::new();
    fs::create_dir_all(sb.home.join(".claude")).unwrap();
    let claude_md = sb.home.join(".claude/CLAUDE.md");
    fs::write(&claude_md, "# Claude private\n").unwrap();
    std::os::unix::fs::symlink(&claude_md, sb.home.join("AGENTS.md")).unwrap();

    let before = sb.snapshot_whole();
    let inf = sb.run(&["infect", "--memory-only", "--host", "claude"]);
    assert_eq!(inf.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&inf.stdout).contains("refused"));
    assert_eq!(
        fs::read_to_string(&claude_md).unwrap(),
        "# Claude private\n"
    );

    let ver = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "claude",
    ]);
    assert_eq!(ver.status.code(), Some(1));
    let v_json: Value = serde_json::from_slice(&ver.stdout).unwrap();
    assert_eq!(v_json["hosts"][0]["status"], "refused");
    assert_eq!(sb.snapshot_whole(), before);

    // 2. Recorded destination of another host: infect Claude with CLAUDE_CONFIG_DIR=shared,
    //    then unset CLAUDE_CONFIG_DIR and set OPENCODE_CONFIG=shared/CLAUDE.md -> refused!
    let sb2 = Sandbox::new();
    let shared_dir = sb2.home.join("shared-slot");
    fs::create_dir_all(&shared_dir).unwrap();
    let shared_file = shared_dir.join("CLAUDE.md");
    fs::write(&shared_file, "{}\n").unwrap();
    assert_ok(&sb2.run_with_env(
        &["infect", "--memory-only", "--host", "claude"],
        &[("CLAUDE_CONFIG_DIR", &shared_dir)],
    ));
    let after_claude = fs::read(&shared_file).unwrap();

    let oc_inf = sb2.run_with_env(
        &["infect", "--memory-only", "--host", "opencode"],
        &[("OPENCODE_CONFIG", &shared_file)],
    );
    assert_eq!(oc_inf.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&oc_inf.stdout).contains("refused"),
        "expected shared recorded-destination refusal:\n{}",
        String::from_utf8_lossy(&oc_inf.stdout)
    );
    assert_eq!(fs::read(&shared_file).unwrap(), after_claude);
}

#[test]
fn triage_6_opencode_cw41_migration_and_refcounted_instruction_file_cleanup() {
    let sb = Sandbox::new();
    let oc_dir = sb.home.join(".config/opencode");
    fs::create_dir_all(&oc_dir).unwrap();
    let oc_json = oc_dir.join("opencode.json");

    // 1. Seed a CW-4.1 owned tagged-prose entry in opencode.json + ledger row.
    let cw41_entry = format!(
        "[makakoo:infect-memory v1] Makakoo Shared Memory. Read {}/data/auto-memory/MEMORY.md at session start. Brain journals and pages live under {}/data/Brain/ (journals/YYYY_MM_DD.md and pages/).",
        sb.makakoo_home.display(),
        sb.makakoo_home.display(),
    );
    let cw41_entry_json = serde_json::to_string(&cw41_entry).unwrap();
    let sep_before = "{\n  \"theme\": \"dark\",\n  \"instructions\": [\n    ";
    let sep_after = "\n  ]\n}\n";
    let file_text = format!("{sep_before}{cw41_entry_json}{sep_after}");
    fs::write(&oc_json, &file_text).unwrap();

    let real_oc = fs::canonicalize(&oc_json).unwrap();
    let state_path = sb.home.join(".local/state/makakoo/memory-infect.json");
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let seeded = serde_json::json!({
        "schemaVersion": 1,
        "revocations": {},
        "entries": [{
            "host": "opencode",
            "resolvedRealPath": real_oc.to_string_lossy(),
            "blockId": "/instructions[tag=makakoo:infect-memory]",
            "createdFile": false,
            "preWriteFileSha256": sha256_bytes(b"{\n  \"theme\": \"dark\"\n}\n"),
            "postWriteFileSha256": sha256_bytes(file_text.as_bytes()),
            "entryBytes": cw41_entry_json,
            "entrySha256": sha256_bytes(cw41_entry_json.as_bytes()),
            "separatorBeforeBytes": ",\n  \"instructions\": [\n    ",
            "separatorAfterBytes": "\n  ]",
            "editKind": "opencode-json",
            "createdInstructionsKey": true,
            "anchorBeforeEmpty": false,
            "entryStartOffset": sep_before.len(),
            "prefixSha256": sha256_bytes(sep_before.as_bytes()),
            "suffixSha256": sha256_bytes(sep_after.as_bytes()),
            "prefixLineDigests": [],
            "opencodeElemIndex": 0,
            "prefixKeyDigests": [&sha256_bytes(b"theme")[..16]],
            "writerVersion": "1",
            "writtenAt": "2026-12-02T00:00:00Z",
            "state": "owned"
        }],
        "pendingOps": []
    });
    fs::write(&state_path, serde_json::to_vec_pretty(&seeded).unwrap()).unwrap();

    // Verify reports CW-4.1 entry as legacyBlockPresent=true and upToDate=false.
    let v_legacy = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "opencode",
    ]);
    assert_eq!(v_legacy.status.code(), Some(1));
    let vl: Value = serde_json::from_slice(&v_legacy.stdout).unwrap();
    assert_verify_json_contract(&vl, &["opencode"], false);
    assert_eq!(vl["hosts"][0]["status"], "configured");
    assert_eq!(vl["hosts"][0]["upToDate"], false);
    assert_eq!(vl["hosts"][0]["legacyBlockPresent"], true);

    // Re-infect migrates CW-4.1 tagged prose to absolute instruction file path!
    let mig = assert_ok(&sb.run(&["infect", "--memory-only", "--host", "opencode"]));
    assert!(mig.contains("updated"), "expected migration update:\n{mig}");
    let instr_file = sb.makakoo_home.join("bootstrap/memory-instructions.md");
    assert!(instr_file.is_file());
    let oc_after: Value = serde_json::from_str(&fs::read_to_string(&oc_json).unwrap()).unwrap();
    assert_eq!(
        oc_after["instructions"],
        serde_json::json!([instr_file.to_string_lossy()])
    );
    let v_migrated = assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "opencode",
    ]));
    let vm: Value = serde_json::from_str(&v_migrated).unwrap();
    assert_verify_json_contract(&vm, &["opencode"], true);
    assert_eq!(vm["hosts"][0]["upToDate"], true);
    assert_eq!(vm["hosts"][0]["legacyBlockPresent"], false);

    // 2. Reference-counted cleanup: add a second OpenCode config under OPENCODE_HOME=alt,
    //    tamper alt so disconnect removes default but conflicts on alt -> generated file MUST survive!
    let oc_alt_dir = sb.home.join("opencode-alt");
    fs::create_dir_all(&oc_alt_dir).unwrap();
    let oc_alt_json = oc_alt_dir.join("opencode.json");
    fs::write(&oc_alt_json, "{\"theme\":\"alt\"}\n").unwrap();
    assert_ok(&sb.run_with_env(
        &["infect", "--memory-only", "--host", "opencode"],
        &[("OPENCODE_HOME", &oc_alt_dir)],
    ));
    let alt_tampered = fs::read_to_string(&oc_alt_json)
        .unwrap()
        .replace("memory-instructions.md", "memory-instructions-user.md");
    fs::write(&oc_alt_json, &alt_tampered).unwrap();

    let u_partial = sb.run(&["uninfect", "--memory-only", "--host", "opencode"]);
    assert_eq!(u_partial.status.code(), Some(1));
    assert!(
        instr_file.is_file(),
        "generated instruction file must NOT be deleted while another OpenCode destination still references it"
    );

    // Restore alt so it can be cleanly disconnected -> now ZERO references remain -> file deleted!
    let restored_alt =
        alt_tampered.replace("memory-instructions-user.md", "memory-instructions.md");
    fs::write(&oc_alt_json, restored_alt).unwrap();
    assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", "opencode"]));
    assert!(
        !instr_file.exists(),
        "generated instruction file must be deleted once no host references it"
    );
}

#[test]
fn codex_verify_legacy_and_cw41_undo() {
    let sb = Sandbox::new();
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    let agents_md = sb.home.join("AGENTS.md");
    let before = sb.snapshot_whole();

    let v1 = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "codex",
    ]);
    assert_eq!(v1.status.code(), Some(1));
    assert!(v1.stderr.is_empty());
    let v1_json: Value = serde_json::from_slice(&v1.stdout).unwrap();
    assert_verify_json_contract(&v1_json, &["codex"], false);
    assert_eq!(v1_json["hosts"][0]["status"], "missing");
    assert_eq!(
        Path::new(v1_json["hosts"][0]["slotPath"].as_str().unwrap()),
        sb.home.join(".codex/AGENTS.md")
    );
    assert_eq!(v1_json["hosts"][0]["legacyBlockPresent"], false);
    assert_eq!(sb.snapshot_whole(), before);

    // 3. Seed a previously owned CW-4.1 Codex block on top of user content with mode 0o640 ->
    //    verify reports legacyBlockPresent=true; uninfect removes it byte-exact and records revocation!
    let orig_user = b"# Codex user rules\r\nkeep-me";
    let cw41_block = "<!-- makakoo:infect-memory START v1 -->\n**Makakoo Shared Memory.** Legacy CW-4.1 block.\n<!-- makakoo:infect-memory END -->";
    let sep_before = "\n\n";
    let sep_after = "\n";
    let combined = format!(
        "{}{}{}{}",
        std::str::from_utf8(orig_user).unwrap(),
        sep_before,
        cw41_block,
        sep_after
    );
    fs::write(&agents_md, &combined).unwrap();
    fs::set_permissions(&agents_md, fs::Permissions::from_mode(0o640)).unwrap();

    let real_agents = fs::canonicalize(&agents_md).unwrap();
    let prefix = format!("{}{}", std::str::from_utf8(orig_user).unwrap(), sep_before);
    let state_path = sb.home.join(".local/state/makakoo/memory-infect.json");
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let seeded = serde_json::json!({
        "schemaVersion": 1,
        "revocations": {},
        "entries": [{
            "host": "codex",
            "resolvedRealPath": real_agents.to_string_lossy(),
            "blockId": "block:makakoo:infect-memory",
            "createdFile": false,
            "preWriteFileSha256": sha256_bytes(orig_user),
            "postWriteFileSha256": sha256_bytes(combined.as_bytes()),
            "entryBytes": cw41_block,
            "entrySha256": sha256_bytes(cw41_block.as_bytes()),
            "separatorBeforeBytes": sep_before,
            "separatorAfterBytes": sep_after,
            "editKind": "markdown-block",
            "createdInstructionsKey": false,
            "anchorBeforeEmpty": false,
            "entryStartOffset": prefix.len(),
            "prefixSha256": sha256_bytes(prefix.as_bytes()),
            "suffixSha256": sha256_bytes(sep_after.as_bytes()),
            "prefixLineDigests": [],
            "opencodeElemIndex": null,
            "prefixKeyDigests": [],
            "writerVersion": "1",
            "writtenAt": "2026-12-02T00:00:00Z",
            "state": "owned"
        }],
        "pendingOps": []
    });
    fs::write(&state_path, serde_json::to_vec_pretty(&seeded).unwrap()).unwrap();

    let v2 = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "codex",
    ]);
    let v2_json: Value = serde_json::from_slice(&v2.stdout).unwrap();
    assert_verify_json_contract(&v2_json, &["codex"], false);
    assert_eq!(v2_json["hosts"][0]["status"], "missing");
    assert_eq!(v2_json["hosts"][0]["legacyBlockPresent"], true);

    assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", "codex"]));
    assert_eq!(fs::read(&agents_md).unwrap(), orig_user);
    assert_eq!(
        fs::metadata(&agents_md).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let st: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert!(st["revocations"].get("codex").is_some());

    let v3 = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "codex",
    ]);
    let v3_json: Value = serde_json::from_slice(&v3.stdout).unwrap();
    assert_eq!(v3_json["hosts"][0]["status"], "revoked");
    assert_eq!(v3_json["hosts"][0]["legacyBlockPresent"], false);
}

#[test]
fn triage_7_verify_distinguishes_installed_from_proposed_memory_paths() {
    let sb = Sandbox::new();
    for h in FIXTURE_HOSTS {
        fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
    }
    assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--host",
        "claude",
        "--host",
        "gemini",
        "--host",
        "opencode",
    ]));
    let paths_a = sb.expected_memory_paths();

    // Switch to MAKAKOO_HOME=B without re-infecting -> MUST report upToDate=false, clean=false,
    // installedMemoryPaths under A, and memoryPaths under B!
    let mh_b = sb.outside.join("makakoo-home-b");
    fs::create_dir_all(&mh_b).unwrap();
    let paths_b = vec![
        mh_b.join("data/auto-memory").to_string_lossy().to_string(),
        mh_b.join("data/Brain/journals")
            .to_string_lossy()
            .to_string(),
        mh_b.join("data/Brain/pages").to_string_lossy().to_string(),
    ];

    let before = sb.snapshot_whole();
    let out = sb.run_with_env(
        &[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            "claude",
            "--host",
            "gemini",
            "--host",
            "opencode",
        ],
        &[("MAKAKOO_HOME", &mh_b), ("HARVEY_HOME", &mh_b)],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stderr.is_empty());
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_verify_json_contract(&parsed, &["claude", "gemini", "opencode"], false);
    for item in parsed["hosts"].as_array().unwrap() {
        assert_eq!(item["status"], "configured");
        assert_eq!(item["upToDate"], false);
        assert_eq!(json_str_vec(&item["installedMemoryPaths"]), paths_a);
        assert_eq!(json_str_vec(&item["memoryPaths"]), paths_b);
    }
    assert_eq!(sb.snapshot_whole(), before);
}

#[test]
fn triage_8_verify_json_always_emits_error_envelope_and_exit_2_on_bad_state() {
    let sb = Sandbox::new();
    let state_path = sb.home.join(".local/state/makakoo/memory-infect.json");
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();

    // 1. Malformed state -> exit 2 + {"error":{"code":"state-malformed","message":"..."}}.
    fs::write(&state_path, "{ not valid json").unwrap();
    let before = sb.snapshot_whole();
    for argv in [
        &[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            "claude",
        ][..],
        &["infect", "--verify", "--json"][..],
    ] {
        let out = sb.run(argv);
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {:?}", argv);
        assert!(
            out.stderr.is_empty(),
            "expected empty stderr for JSON error envelope: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("expected JSON envelope for {:?}: {e}", argv));
        let top_keys: BTreeSet<&str> = parsed
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(top_keys, BTreeSet::from(["error"]));
        let err_obj = parsed["error"].as_object().unwrap();
        let err_keys: BTreeSet<&str> = err_obj.keys().map(String::as_str).collect();
        assert_eq!(err_keys, BTreeSet::from(["code", "message"]));
        assert_eq!(err_obj["code"].as_str(), Some("state-malformed"));
        assert!(!err_obj["message"].as_str().unwrap().is_empty());
    }
    assert_eq!(sb.snapshot_whole(), before);

    // 2. Unreadable state (chmod 000) -> exit 2 + {"error":{"code":"state-unreadable","message":"..."}}.
    fs::write(
        &state_path,
        r#"{"schemaVersion":1,"revocations":{},"entries":[],"pendingOps":[]}"#,
    )
    .unwrap();
    fs::set_permissions(&state_path, fs::Permissions::from_mode(0o000)).unwrap();
    let out_unreadable = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "claude",
    ]);
    // Restore permissions before asserting so TempDir cleanup always succeeds.
    fs::set_permissions(&state_path, fs::Permissions::from_mode(0o600)).unwrap();

    // Note: if running as root in a container, chmod 000 is still readable; skip chmod-specific assert only for euid 0.
    let is_root = unsafe { libc::geteuid() == 0 };
    if !is_root {
        assert_eq!(out_unreadable.status.code(), Some(2));
        assert!(out_unreadable.stderr.is_empty());
        let parsed: Value = serde_json::from_slice(&out_unreadable.stdout).unwrap();
        assert_eq!(parsed["error"]["code"], "state-unreadable");
        assert!(!parsed["error"]["message"].as_str().unwrap().is_empty());
    }
}

#[test]
fn triage_9_memory_paths_canonicalize_symlinked_data_and_brain_dirs() {
    let sb = Sandbox::new();
    fs::create_dir_all(sb.home.join(".claude")).unwrap();

    let real_data = sb.outside.join("real-data-store");
    let real_brain = sb.outside.join("real-brain-store");
    fs::create_dir_all(real_data.join("auto-memory")).unwrap();
    fs::create_dir_all(real_brain.join("journals")).unwrap();
    fs::create_dir_all(real_brain.join("pages")).unwrap();

    // Symlink $MAKAKOO_HOME/data -> real_data, and real_data/Brain -> real_brain.
    std::os::unix::fs::symlink(&real_data, sb.makakoo_home.join("data")).unwrap();
    std::os::unix::fs::symlink(&real_brain, real_data.join("Brain")).unwrap();

    let expected_canon = vec![
        real_data.join("auto-memory").to_string_lossy().to_string(),
        real_brain.join("journals").to_string_lossy().to_string(),
        real_brain.join("pages").to_string_lossy().to_string(),
    ];

    let before = sb.snapshot_whole();
    let v_before = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "claude",
    ]);
    assert_eq!(v_before.status.code(), Some(1));
    let vb: Value = serde_json::from_slice(&v_before.stdout).unwrap();
    assert_eq!(json_str_vec(&vb["hosts"][0]["memoryPaths"]), expected_canon);
    assert_eq!(sb.snapshot_whole(), before);

    assert_ok(&sb.run(&["infect", "--memory-only", "--host", "claude"]));
    let claude_text = fs::read_to_string(sb.home.join(".claude/CLAUDE.md")).unwrap();
    for p in &expected_canon {
        assert!(
            claude_text.contains(p),
            "installed pointer must name canonicalized memory dir {p}:\n{claude_text}"
        );
    }
    let v_after = assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "claude",
    ]));
    let va: Value = serde_json::from_str(&v_after).unwrap();
    assert_verify_json_contract(&va, &["claude"], true);
    assert_eq!(json_str_vec(&va["hosts"][0]["memoryPaths"]), expected_canon);
    assert_eq!(
        json_str_vec(&va["hosts"][0]["installedMemoryPaths"]),
        expected_canon
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 8. Matrix — CLI `--verify --json` contract & whole-sandbox read-only proof
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_verify_json_all_statuses_and_strictly_readonly() {
    for target in FIXTURE_HOSTS {
        let sb = Sandbox::new();
        fs::create_dir_all(target.presence_path(&sb.home)).unwrap();
        let slot = target.slot_path(&sb.home);
        let expected_slot_str = slot.to_string_lossy().to_string();
        let expected_mem = sb.expected_memory_paths();
        let expected_persist = sb.expected_persists_after_disconnect();

        let assert_verify = |expected_status: &str,
                             expected_code: i32,
                             expected_clean: bool,
                             expected_slot_override: Option<&Path>| {
            let whole_before = sb.snapshot_whole();

            let out = sb.run(&[
                "infect",
                "--memory-only",
                "--verify",
                "--json",
                "--host",
                target.id,
            ]);
            assert_eq!(
                out.status.code(),
                Some(expected_code),
                "host {} status {}: unexpected exit code {:?}\nstdout: {}\nstderr: {}",
                target.id,
                expected_status,
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.stderr.is_empty(),
                "host {} status {}: --verify --json leaked stderr: {}",
                target.id,
                expected_status,
                String::from_utf8_lossy(&out.stderr)
            );
            let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
            assert_verify_json_contract(&parsed, &[target.id], expected_clean);
            let h = &parsed["hosts"][0];
            assert_eq!(h["status"], expected_status);
            let exp_slot = expected_slot_override
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| expected_slot_str.clone());
            assert_eq!(h["slotPath"], exp_slot);
            assert_eq!(h["format"], target.format);
            assert_eq!(h["entry"], target.entry);
            assert_eq!(json_str_vec(&h["memoryPaths"]), expected_mem);
            assert_eq!(
                json_str_vec(&h["persistsAfterDisconnect"]),
                expected_persist
            );

            // Strictly read-only across the WHOLE sandbox (HOME + MAKAKOO_HOME + outside),
            // including file modes and new/removed paths (Triage #9, Codex P2-9)!
            assert_eq!(
                sb.snapshot_whole(),
                whole_before,
                "host {} status {}: --verify --json mutated sandbox",
                target.id,
                expected_status
            );
        };

        // 1. missing (absent slot file)
        assert_verify("missing", 1, false, None);

        // 2. not-owned (pre-existing unmanaged block without ledger entry)
        fs::write(&slot, target.unmanaged_content).unwrap();
        assert_verify("not-owned", 1, false, None);

        // 3. refused (malformed syntax)
        fs::write(&slot, target.malformed_content).unwrap();
        assert_verify("refused", 1, false, None);

        // 4. refused (symlink escaping to sb.outside -> assert outside file bytes AND mode unchanged!)
        fs::remove_file(&slot).unwrap();
        let outside_file = sb.outside.join(format!("escape-{}.txt", target.id));
        fs::write(&outside_file, b"outside secret bytes\n").unwrap();
        fs::set_permissions(&outside_file, fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&outside_file, &slot).unwrap();
        assert_verify("refused", 1, false, Some(&outside_file));
        assert_eq!(fs::read(&outside_file).unwrap(), b"outside secret bytes\n");
        assert_eq!(
            fs::metadata(&outside_file).unwrap().permissions().mode() & 0o777,
            0o640
        );
        fs::remove_file(&slot).unwrap();

        // 5. configured (clean infect)
        fs::write(&slot, target.initial_content).unwrap();
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert_verify("configured", 0, true, None);

        // 6. conflict (user edited owned block/entry)
        let installed = fs::read_to_string(&slot).unwrap();
        let tampered = target.tamper_owned_block(&installed);
        fs::write(&slot, &tampered).unwrap();
        assert_verify("conflict", 1, false, None);

        // 7. revoked-block-present (uninfect on conflict revokes while block remains on disk)
        let u_conflict = sb.run(&["uninfect", "--memory-only", "--host", target.id]);
        assert_eq!(u_conflict.status.code(), Some(1));
        assert_verify("revoked-block-present", 1, false, None);

        // 8. revoked (clean re-infect then clean uninfect)
        fs::write(&slot, target.initial_content).unwrap();
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", target.id]));
        assert_verify("revoked", 1, false, None);
    }

    // Also verify non-default host ordering is preserved verbatim on CLI `--verify --json`.
    let sb = Sandbox::new();
    let before = sb.snapshot_whole();
    let ordered = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "opencode",
        "--host",
        "gemini",
        "--host",
        "claude",
        "--host",
        "codex",
    ]);
    assert_eq!(ordered.status.code(), Some(1));
    assert!(ordered.stderr.is_empty());
    let parsed: Value = serde_json::from_slice(&ordered.stdout).unwrap();
    assert_verify_json_contract(&parsed, &["opencode", "gemini", "claude", "codex"], false);
    assert_eq!(sb.snapshot_whole(), before);
}

// ═══════════════════════════════════════════════════════════════════════════
// 9. `--help` documents the host registry, repair, CODEX_HOME, and JSON schema
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn help_documents_memory_only_verify_json_schema_and_error_envelope() {
    let sb = Sandbox::new();
    let help = assert_ok(&sb.run(&["infect", "--help"]));
    for needle in [
        "--memory-only",
        "--repair",
        "--host",
        "codex",
        "claude",
        "gemini",
        "opencode",
        "CODEX_HOME",
        "vibe",
        "cursor",
        "qwen",
        "pi",
        "kimi",
        "cli_hosts.json",
        "memory-instructions.md",
        "slotPath",
        "format",
        "opencode-json",
        "entry",
        "instructionFile",
        "upToDate",
        "memoryPaths",
        "installedMemoryPaths",
        "persistsAfterDisconnect",
        "legacyBlockPresent",
        "residualWiring",
        "reason",
        "refused",
        "state-unreadable",
        "state-malformed",
    ] {
        assert!(
            help.contains(needle),
            "makakoo infect --help missing '{needle}':\n{help}"
        );
    }
}
