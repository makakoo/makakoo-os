//! CW-4.2 per-host proof matrix for the four bounded memory-only slots:
//! `codex`, `claude`, `gemini`, and `opencode`.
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

use std::collections::BTreeMap;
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

const FOUR_HOSTS: [HostCase; 4] = [
    HostCase {
        id: "codex",
        presence_dir: ".codex",
        slot_rel: "AGENTS.md",
        format: "markdown",
        entry: "block:makakoo:infect-memory",
        initial_content: b"# Codex User Rules\n",
        quirky_content: b"# Codex quirky\r\nno-trailing-newline",
        unmanaged_content: b"<!-- makakoo:infect-memory START v1 -->\nunmanaged codex\n<!-- makakoo:infect-memory END -->\n",
        malformed_content: b"# Codex\n<!-- makakoo:infect-memory START v1 -->\nunclosed\n",
    },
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
        entry: "/instructions[tag=makakoo:infect-memory]",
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

    fn contains_memory_marker(self, text: &str) -> bool {
        if self.is_opencode() {
            text.contains("[makakoo:infect-memory v1]")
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
                raw.contains("Makakoo Shared Memory."),
                "missing OpenCode memory text"
            );
            raw.replace("Makakoo Shared Memory.", "USER TAMPERED ENTRY.")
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
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, String> {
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
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&p).unwrap_or_default();
                out.insert(rel, format!("symlink:{}", target.display()));
            } else if meta.is_dir() {
                out.insert(rel, "dir".to_string());
                walk(base, &p, out);
            } else if meta.file_type().is_file() {
                let data = fs::read(&p).unwrap();
                out.insert(rel, format!("file:{}", sha256_bytes(&data)));
            } else {
                out.insert(rel, "special".to_string());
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

// ═══════════════════════════════════════════════════════════════════════════
// 1. Bounded coverage: ONLY codex, claude, gemini, opencode
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn bounded_host_allowlist_refuses_unsupported_hosts_before_touching_files() {
    let sb = Sandbox::new();
    for h in FOUR_HOSTS {
        fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
        fs::write(h.slot_path(&sb.home), h.initial_content).unwrap();
    }
    // Also seed real catalog host directories to prove none are ever touched.
    for extra in [".cursor", ".vibe", ".qwen", ".pi", ".kimi/agents/makakoo"] {
        fs::create_dir_all(sb.home.join(extra)).unwrap();
    }

    let home_before = snapshot_tree(&sb.home);
    let mh_before = snapshot_tree(&sb.makakoo_home);

    let invalid_invocations: &[&[&str]] = &[
        &["infect", "--memory-only", "--host", "cursor"],
        &["infect", "--memory-only", "--host", "copilot"],
        &["infect", "--memory-only", "--host", "vibe"],
        &["infect", "--memory-only", "--host", "qwen"],
        &["infect", "--memory-only", "--host", "pi"],
        &["infect", "--memory-only", "--host", "kimi"],
        &["infect", "--memory-only", "--host", "opencode2"],
        &["infect", "--memory-only", "--host", "claude-code"],
        &["infect", "--memory-only", "--host", "all"],
        &["infect", "--memory-only", "--host", ""],
        // Mixed valid + invalid must fail BEFORE touching the valid host!
        &[
            "infect",
            "--memory-only",
            "--host",
            "codex",
            "--host",
            "cursor",
        ],
        &["infect", "--memory-only", "--host", "claude,copilot"],
        // Verify --json and uninfect must enforce the exact same boundary.
        &[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            "cursor",
        ],
        &[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            "codex",
            "--host",
            "copilot",
        ],
        &["uninfect", "--memory-only", "--host", "cursor"],
        &["uninfect", "--memory-only", "--host", "codex,copilot"],
    ];

    for argv in invalid_invocations {
        let out = sb.run(argv);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {:?}, got {:?}\nstdout: {}\nstderr: {}",
            argv,
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "refused --host invocation {:?} must not emit stdout: {}",
            argv,
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unsupported --host")
                && stderr.contains("codex, claude, gemini, opencode"),
            "expected clear supported-host error on stderr for {:?}, got: {stderr}",
            argv
        );
    }

    assert_eq!(
        snapshot_tree(&sb.home),
        home_before,
        "unsupported --host must never modify HOME"
    );
    assert_eq!(
        snapshot_tree(&sb.makakoo_home),
        mh_before,
        "unsupported --host must never modify MAKAKOO_HOME"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. Exact target resolution per host (Codex ~/AGENTS.md, OpenCode precedence)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn exact_target_resolution_per_host() {
    let sb = Sandbox::new();
    for h in FOUR_HOSTS {
        fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
    }

    // Plant sentinel at ~/.codex/AGENTS.md to prove Codex targets ~/AGENTS.md, NOT ~/.codex/AGENTS.md.
    let wrong_codex_agents = sb.home.join(".codex/AGENTS.md");
    fs::write(&wrong_codex_agents, "# NOT THE CODEX SLOT\n").unwrap();

    // 1. Default targets for all 4 hosts.
    assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--host",
        "codex",
        "--host",
        "claude",
        "--host",
        "gemini",
        "--host",
        "opencode",
    ]));

    let expected_default = [
        ("codex", sb.home.join("AGENTS.md"), "markdown"),
        ("claude", sb.home.join(".claude/CLAUDE.md"), "markdown"),
        ("gemini", sb.home.join(".gemini/GEMINI.md"), "markdown"),
        (
            "opencode",
            sb.home.join(".config/opencode/opencode.json"),
            "opencode-json",
        ),
    ];

    let v_out = assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "codex",
        "--host",
        "claude",
        "--host",
        "gemini",
        "--host",
        "opencode",
    ]));
    let v_json: Value = serde_json::from_str(&v_out).unwrap();
    assert_eq!(v_json["clean"], true);
    let hosts_arr = v_json["hosts"].as_array().unwrap();
    assert_eq!(hosts_arr.len(), 4);

    for (idx, (id, expected_path, expected_fmt)) in expected_default.iter().enumerate() {
        let item = &hosts_arr[idx];
        assert_eq!(item["host"], *id);
        assert_eq!(item["status"], "configured");
        assert_eq!(item["slotPath"], expected_path.to_string_lossy().as_ref());
        assert_eq!(item["format"], *expected_fmt);
        assert!(expected_path.is_file(), "expected slot file for {id}");
    }

    // ~/.codex/AGENTS.md MUST remain byte-identical!
    assert_eq!(
        fs::read_to_string(&wrong_codex_agents).unwrap(),
        "# NOT THE CODEX SLOT\n"
    );

    // Even when CODEX_HOME is overridden, Codex's memory slot stays $HOME/AGENTS.md.
    let custom_codex_home = sb.home.join("custom-codex-home");
    fs::create_dir_all(&custom_codex_home).unwrap();
    let v_codex = assert_ok(&sb.run_with_env(
        &[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            "codex",
        ],
        &[("CODEX_HOME", &custom_codex_home)],
    ));
    let vc: Value = serde_json::from_str(&v_codex).unwrap();
    assert_eq!(
        vc["hosts"][0]["slotPath"],
        sb.home.join("AGENTS.md").to_string_lossy().as_ref()
    );

    // 2. OpenCode env precedence: OPENCODE_CONFIG > OPENCODE_HOME > XDG_CONFIG_HOME > default.
    let oc_cfg_dir = sb.home.join("oc-cfg-dir");
    let oc_cfg_file = oc_cfg_dir.join("explicit.json");
    let oc_home = sb.home.join("oc-home-dir");
    let xdg_dir = sb.home.join("oc-xdg-dir");
    fs::create_dir_all(&oc_cfg_dir).unwrap();
    fs::write(&oc_cfg_file, "{\"theme\":\"cfg\"}\n").unwrap();
    fs::create_dir_all(&oc_home).unwrap();
    fs::write(oc_home.join("opencode.json"), "{\"theme\":\"home\"}\n").unwrap();
    fs::create_dir_all(xdg_dir.join("opencode")).unwrap();
    fs::write(
        xdg_dir.join("opencode/opencode.json"),
        "{\"theme\":\"xdg\"}\n",
    )
    .unwrap();

    let precedence_tiers: &[(&[(&str, &Path)], PathBuf)] = &[
        (
            &[
                ("OPENCODE_CONFIG", &oc_cfg_file),
                ("OPENCODE_HOME", &oc_home),
                ("XDG_CONFIG_HOME", &xdg_dir),
            ],
            oc_cfg_file.clone(),
        ),
        (
            &[("OPENCODE_HOME", &oc_home), ("XDG_CONFIG_HOME", &xdg_dir)],
            oc_home.join("opencode.json"),
        ),
        (
            &[("XDG_CONFIG_HOME", &xdg_dir)],
            xdg_dir.join("opencode/opencode.json"),
        ),
        (&[], sb.home.join(".config/opencode/opencode.json")),
    ];

    for (env_vars, expected_target) in precedence_tiers {
        assert_ok(&sb.run_with_env(&["infect", "--memory-only", "--host", "opencode"], env_vars));
        let v_oc = assert_ok(&sb.run_with_env(
            &[
                "infect",
                "--memory-only",
                "--verify",
                "--json",
                "--host",
                "opencode",
            ],
            env_vars,
        ));
        let parsed: Value = serde_json::from_str(&v_oc).unwrap();
        let entry = &parsed["hosts"][0];
        assert_eq!(entry["status"], "configured");
        assert_eq!(
            entry["slotPath"],
            expected_target.to_string_lossy().as_ref()
        );
        assert_eq!(entry["format"], "opencode-json");
        assert_eq!(entry["entry"], "/instructions[tag=makakoo:infect-memory]");
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(expected_target).unwrap()).unwrap();
        let instr = doc["instructions"].as_array().unwrap();
        assert!(
            instr.iter().any(|v| v
                .as_str()
                .unwrap_or("")
                .starts_with("[makakoo:infect-memory v1]")),
            "expected tagged memory entry in {}",
            expected_target.display()
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 3. Matrix — Isolation (table-driven over all 4 hosts)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_isolation() {
    for target in FOUR_HOSTS {
        let sb = Sandbox::new();

        // Seed all 4 host slots plus unrelated config/hook/catalog files.
        for h in FOUR_HOSTS {
            fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
            fs::write(h.slot_path(&sb.home), h.initial_content).unwrap();
        }
        let unrelated_files: Vec<(PathBuf, &[u8])> = vec![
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
        ];
        for (p, content) in &unrelated_files {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }

        // Snapshot all files before infecting ONLY `target`.
        let mut expected_unchanged: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        for other in FOUR_HOSTS {
            if other.id != target.id {
                let p = other.slot_path(&sb.home);
                expected_unchanged.push((p.clone(), fs::read(&p).unwrap()));
            }
        }
        for (p, _) in &unrelated_files {
            expected_unchanged.push((p.clone(), fs::read(p).unwrap()));
        }

        let stdout = assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert!(
            stdout.contains(target.id) && stdout.contains("installed"),
            "host {}: expected installed summary, got:\n{stdout}",
            target.id
        );

        // Target slot MUST contain memory-only block and ZERO persona text.
        let target_text = fs::read_to_string(target.slot_path(&sb.home)).unwrap();
        assert!(
            target.contains_memory_marker(&target_text),
            "host {}: missing memory marker in:\n{target_text}",
            target.id
        );
        assert!(
            !target.contains_legacy_marker(&target_text),
            "host {}: legacy global marker leaked into:\n{target_text}",
            target.id
        );
        assert!(
            !target_text.to_ascii_lowercase().contains("harvey"),
            "host {}: persona leaked into:\n{target_text}",
            target.id
        );
        assert!(
            !target_text.contains("/Users/sebastian"),
            "host {}: hardcoded user path leaked into:\n{target_text}",
            target.id
        );
        assert!(
            target_text.contains(&sb.makakoo_home.to_string_lossy().to_string()),
            "host {}: pointer not rooted in sandbox MAKAKOO_HOME:\n{target_text}",
            target.id
        );

        // Every other host's slot AND every unrelated file MUST be byte-identical.
        for (path, before) in &expected_unchanged {
            let after = fs::read(path).unwrap();
            assert_eq!(
                &after,
                before,
                "host {}: infecting {} modified unrelated path {}",
                target.id,
                target.id,
                path.display()
            );
        }

        // No global bootstrap, no symlinks, no hooks, no absent catalog dirs created.
        assert!(!sb.makakoo_home.join("bootstrap/global.md").exists());
        assert!(!sb.home.join(".codex/memory").exists());
        assert!(!sb.home.join(".gemini/hooks").exists());
        assert!(!sb.home.join(".config/opencode/hooks").exists());
        assert!(!sb.home.join(".qwen").exists());
        assert!(!sb.home.join(".pi").exists());
        assert!(!sb.home.join(".kimi").exists());
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. Matrix — Conflict (table-driven over all 4 hosts)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_conflict() {
    for target in FOUR_HOSTS {
        let sb = Sandbox::new();
        fs::create_dir_all(target.presence_path(&sb.home)).unwrap();
        let slot = target.slot_path(&sb.home);
        fs::write(&slot, target.initial_content).unwrap();

        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));

        // Simulate user editing inside our owned block/entry.
        let installed = fs::read_to_string(&slot).unwrap();
        let tampered = target.tamper_owned_block(&installed);
        fs::write(&slot, &tampered).unwrap();
        let tampered_bytes = fs::read(&slot).unwrap();

        // 1. Verify reports conflict and writes nothing.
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
        assert_eq!(v_json["clean"], false);
        assert_eq!(v_json["hosts"][0]["status"], "conflict");
        assert_eq!(fs::read(&slot).unwrap(), tampered_bytes);

        // 2. Re-infect reports conflict and writes nothing.
        let i_out = sb.run(&["infect", "--memory-only", "--host", target.id]);
        assert_eq!(i_out.status.code(), Some(1), "host {}", target.id);
        assert!(
            String::from_utf8_lossy(&i_out.stdout).contains("conflict"),
            "host {}: expected conflict in infect output",
            target.id
        );
        assert_eq!(
            fs::read(&slot).unwrap(),
            tampered_bytes,
            "host {}: infect overwrote user-edited owned block",
            target.id
        );

        // 3. Uninfect reports conflict, writes nothing, and STILL records durable revocation.
        let u_out = sb.run(&["uninfect", "--memory-only", "--host", target.id]);
        assert_eq!(u_out.status.code(), Some(1), "host {}", target.id);
        assert!(
            String::from_utf8_lossy(&u_out.stdout).contains("conflict"),
            "host {}: expected conflict in uninfect output",
            target.id
        );
        assert_eq!(
            fs::read(&slot).unwrap(),
            tampered_bytes,
            "host {}: uninfect overwrote user-edited owned block",
            target.id
        );

        let state: Value = serde_json::from_str(
            &fs::read_to_string(sb.home.join(".local/state/makakoo/memory-infect.json")).unwrap(),
        )
        .unwrap();
        assert!(
            state["revocations"].get(target.id).is_some(),
            "host {}: revocation must persist even when undo hits conflict",
            target.id
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. Matrix — Repair (scoped + watchdog + global; never revoked/never-infected)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_repair() {
    assert!(
        watchdog_script().is_file(),
        "expected watchdog script at {}",
        watchdog_script().display()
    );

    for (idx, target) in FOUR_HOSTS.iter().enumerate() {
        let revoked_host = FOUR_HOSTS[(idx + 1) % FOUR_HOSTS.len()];
        let never_infected = FOUR_HOSTS[(idx + 2) % FOUR_HOSTS.len()];

        let sb = Sandbox::new();
        for h in FOUR_HOSTS {
            fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
        }
        fs::create_dir_all(sb.makakoo_home.join("data/auto-memory")).unwrap();

        let target_slot = target.slot_path(&sb.home);
        let never_slot = never_infected.slot_path(&sb.home);
        fs::write(&target_slot, target.initial_content).unwrap();
        fs::write(&never_slot, never_infected.initial_content).unwrap();

        // Authorize `target`, infect-then-revoke `revoked_host`, NEVER infect `never_infected`.
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", revoked_host.id]));
        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", revoked_host.id]));
        assert!(
            !revoked_host.slot_path(&sb.home).exists(),
            "revoked host {} newly created slot should be unlinked",
            revoked_host.id
        );
        let never_before = fs::read(&never_slot).unwrap();

        // (A) Strip owned block from target slot (user content kept) ->
        //     direct `infect --memory-only --host X` restores it.
        fs::write(&target_slot, target.initial_content).unwrap();
        let v_missing = sb.run(&[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            target.id,
        ]);
        assert_eq!(v_missing.status.code(), Some(1));
        let vm: Value = serde_json::from_slice(&v_missing.stdout).unwrap();
        assert_eq!(vm["hosts"][0]["status"], "missing");

        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        let restored_a = fs::read_to_string(&target_slot).unwrap();
        assert!(target.contains_memory_marker(&restored_a));
        assert_ok(&sb.run(&[
            "infect",
            "--memory-only",
            "--verify",
            "--json",
            "--host",
            target.id,
        ]));
        assert!(!revoked_host.slot_path(&sb.home).exists());
        assert_eq!(fs::read(&never_slot).unwrap(), never_before);

        // (B) Delete target slot completely -> watchdog heals ONLY `target`
        //     via scoped repair; NEVER heals revoked or never-infected hosts.
        fs::remove_file(&target_slot).unwrap();
        let wd_out = sb.run_watchdog();
        assert_eq!(
            wd_out.status.code(),
            Some(0),
            "host {}: watchdog failed to heal deleted slot\nstdout: {}\nstderr: {}",
            target.id,
            String::from_utf8_lossy(&wd_out.stdout),
            String::from_utf8_lossy(&wd_out.stderr)
        );
        let restored_b = fs::read_to_string(&target_slot).unwrap();
        assert!(
            target.contains_memory_marker(&restored_b),
            "host {}: watchdog did not restore memory-only block:\n{restored_b}",
            target.id
        );
        assert!(
            !target.contains_legacy_marker(&restored_b),
            "host {}: watchdog leaked legacy global block:\n{restored_b}",
            target.id
        );
        assert!(
            !revoked_host.slot_path(&sb.home).exists(),
            "host {}: watchdog resurrected revoked host {}",
            target.id,
            revoked_host.id
        );
        assert_eq!(
            fs::read(&never_slot).unwrap(),
            never_before,
            "host {}: watchdog modified never-infected host {}",
            target.id,
            never_infected.id
        );
        assert!(
            !sb.makakoo_home.join("bootstrap/global.md").exists(),
            "host {}: scoped watchdog must not install global bootstrap",
            target.id
        );

        // (C) Stale untouched owned block (MAKAKOO_HOME relocated) ->
        //     direct `infect --memory-only --host X` repairs/updates in place.
        let mh2 = sb.outside.join(format!("makakoo-relocated-{}", target.id));
        fs::create_dir_all(&mh2).unwrap();
        let upd_out = assert_ok(&sb.run_with_env(
            &["infect", "--memory-only", "--host", target.id],
            &[("MAKAKOO_HOME", &mh2), ("HARVEY_HOME", &mh2)],
        ));
        assert!(
            upd_out.contains("updated"),
            "host {}: expected in-place updated repair, got:\n{upd_out}",
            target.id
        );
        let after_upd = fs::read_to_string(&target_slot).unwrap();
        assert!(after_upd.contains(&mh2.to_string_lossy().to_string()));
        assert_ok(&sb.run_with_env(
            &[
                "infect",
                "--memory-only",
                "--verify",
                "--json",
                "--host",
                target.id,
            ],
            &[("MAKAKOO_HOME", &mh2), ("HARVEY_HOME", &mh2)],
        ));

        // (D) Damaged/user-edited owned block -> watchdog does NOT overwrite (exits 1).
        let tampered = target.tamper_owned_block(&after_upd);
        fs::write(&target_slot, &tampered).unwrap();
        let wd_conflict = sb.run_watchdog();
        assert_eq!(
            wd_conflict.status.code(),
            Some(1),
            "host {}: watchdog must exit 1 on user-edited owned block conflict",
            target.id
        );
        assert_eq!(
            fs::read_to_string(&target_slot).unwrap(),
            tampered,
            "host {}: watchdog must not overwrite conflicted owned block",
            target.id
        );
        assert!(!revoked_host.slot_path(&sb.home).exists());
        assert_eq!(fs::read(&never_slot).unwrap(), never_before);

        // (E) Global infect (`makakoo infect --global`) NEVER writes memory/bootstrap
        //     content to the revoked host!
        let _global = sb.run(&["infect", "--global"]);
        let revoked_slot = revoked_host.slot_path(&sb.home);
        if revoked_slot.exists() {
            // OpenCode's MCP config shares opencode.json; verify ZERO instructions/memory written.
            assert!(
                revoked_host.is_opencode(),
                "host {}: infect --global recreated revoked non-opencode slot {}",
                target.id,
                revoked_slot.display()
            );
            let oc_text = fs::read_to_string(&revoked_slot).unwrap();
            assert!(!revoked_host.contains_memory_marker(&oc_text));
            assert!(!revoked_host.contains_legacy_marker(&oc_text));
            let parsed: Value = serde_json::from_str(&oc_text).unwrap();
            assert!(
                parsed.get("instructions").is_none(),
                "infect --global must not write instructions for revoked opencode: {oc_text}"
            );
        }
        if revoked_host.id == "codex" && sb.home.join(".codex/config.toml").exists() {
            let toml_text = fs::read_to_string(sb.home.join(".codex/config.toml")).unwrap();
            assert!(
                !toml_text.contains("model_instructions_file"),
                "infect --global injected model_instructions_file for revoked codex"
            );
        }
    }
}

#[test]
fn watchdog_never_touches_never_infected_hosts_after_all_memory_only_hosts_revoked() {
    for revoked_host in FOUR_HOSTS {
        let sb = Sandbox::new();
        for h in FOUR_HOSTS {
            fs::create_dir_all(h.presence_path(&sb.home)).unwrap();
        }
        for h in FOUR_HOSTS {
            if h.id != revoked_host.id {
                fs::write(h.slot_path(&sb.home), h.initial_content).unwrap();
            }
        }

        // Infect and revoke a single host; all other 3 were NEVER infected.
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", revoked_host.id]));
        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", revoked_host.id]));

        let home_before = snapshot_tree(&sb.home);
        let mh_before = snapshot_tree(&sb.makakoo_home);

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
            snapshot_tree(&sb.home),
            home_before,
            "revoked {}: watchdog must not touch revoked or never-infected hosts",
            revoked_host.id
        );
        assert_eq!(
            snapshot_tree(&sb.makakoo_home),
            mh_before,
            "revoked {}: watchdog must not install global bootstrap",
            revoked_host.id
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 6. Matrix — Undo (byte-exact untouched + edited elsewhere + memory persists)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_undo() {
    for target in FOUR_HOSTS {
        let sb = Sandbox::new();
        fs::create_dir_all(target.presence_path(&sb.home)).unwrap();
        let slot = target.slot_path(&sb.home);

        // Seed saved shared-memory files to prove uninfect NEVER erases them.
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

        // (A) Pre-existing quirky file with custom permissions 0o640 -> byte-exact undo + mode preserved.
        fs::write(&slot, target.quirky_content).unwrap();
        fs::set_permissions(&slot, fs::Permissions::from_mode(0o640)).unwrap();

        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", target.id]));

        assert_eq!(
            fs::read(&slot).unwrap(),
            target.quirky_content,
            "host {}: untouched pre-existing file failed byte-exact undo",
            target.id
        );
        assert_eq!(
            fs::metadata(&slot).unwrap().permissions().mode() & 0o777,
            0o640,
            "host {}: file mode was not preserved across infect/uninfect",
            target.id
        );

        // (B) Newly created file -> unlinked cleanly on untouched undo.
        fs::remove_file(&slot).unwrap();
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert!(
            slot.is_file(),
            "host {}: expected newly created slot",
            target.id
        );
        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", target.id]));
        assert!(
            !slot.exists(),
            "host {}: newly created slot should be unlinked on undo",
            target.id
        );

        // (C) User edits elsewhere in the file after infect -> preserved on undo.
        fs::write(&slot, target.initial_content).unwrap();
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        let after_infect = fs::read_to_string(&slot).unwrap();
        let with_user_edit = target.edit_elsewhere(&after_infect);
        fs::write(&slot, &with_user_edit).unwrap();

        assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", target.id]));
        let restored = fs::read_to_string(&slot).unwrap();
        assert!(
            !target.contains_memory_marker(&restored),
            "host {}: memory marker remained after undo:\n{restored}",
            target.id
        );
        if target.is_opencode() {
            let parsed: Value = serde_json::from_str(&restored).unwrap();
            assert_eq!(parsed["theme"], "solarized");
            assert!(parsed.get("instructions").is_none());
        } else {
            assert!(
                restored.contains("# User footer added after infect"),
                "host {}: user footer lost on undo:\n{restored}",
                target.id
            );
            assert!(
                restored.contains(std::str::from_utf8(target.initial_content).unwrap().trim()),
                "host {}: original user heading lost on undo:\n{restored}",
                target.id
            );
        }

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
        assert!(sb
            .home
            .join(".local/state/makakoo/memory-infect.json")
            .is_file());
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 7. Matrix — `--verify --json` for every status + strictly read-only
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn matrix_per_host_verify_json_all_statuses_and_strictly_readonly() {
    for target in FOUR_HOSTS {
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
            let home_before = snapshot_tree(&sb.home);
            let mh_before = snapshot_tree(&sb.makakoo_home);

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
            let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
            assert_eq!(parsed["schemaVersion"], 1);
            assert_eq!(parsed["mode"], "memory-only");
            assert_eq!(parsed["clean"], expected_clean);
            let hosts = parsed["hosts"].as_array().unwrap();
            assert_eq!(hosts.len(), 1);
            let h = &hosts[0];
            assert_eq!(h["host"], target.id);
            assert_eq!(h["status"], expected_status);
            let exp_slot = expected_slot_override
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| expected_slot_str.clone());
            assert_eq!(
                h["slotPath"], exp_slot,
                "host {} status {}: wrong slotPath",
                target.id, expected_status
            );
            assert_eq!(h["format"], target.format);
            assert_eq!(h["entry"], target.entry);
            assert_eq!(json_str_vec(&h["memoryPaths"]), expected_mem);
            assert_eq!(
                json_str_vec(&h["persistsAfterDisconnect"]),
                expected_persist
            );

            // Strictly read-only: zero changes anywhere in HOME or MAKAKOO_HOME.
            assert_eq!(
                snapshot_tree(&sb.home),
                home_before,
                "host {} status {}: --verify --json mutated HOME",
                target.id,
                expected_status
            );
            assert_eq!(
                snapshot_tree(&sb.makakoo_home),
                mh_before,
                "host {} status {}: --verify --json mutated MAKAKOO_HOME",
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

        // 4. refused (symlink escaping outside approved roots)
        fs::remove_file(&slot).unwrap();
        let outside_file = sb.outside.join(format!("escape-{}.txt", target.id));
        fs::write(&outside_file, "outside\n").unwrap();
        std::os::unix::fs::symlink(&outside_file, &slot).unwrap();
        assert_verify("refused", 1, false, Some(&outside_file));
        fs::remove_file(&slot).unwrap();

        // 5. configured (clean infect)
        fs::write(&slot, target.initial_content).unwrap();
        assert_ok(&sb.run(&["infect", "--memory-only", "--host", target.id]));
        assert_verify("configured", 0, true, None);

        // 6. conflict (user edited owned block)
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
}

// ═══════════════════════════════════════════════════════════════════════════
// 8. `--help` documents the bounded hosts and `--verify --json` schema
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn help_documents_memory_only_verify_json_schema() {
    let sb = Sandbox::new();
    let help = assert_ok(&sb.run(&["infect", "--help"]));
    for needle in [
        "--memory-only",
        "--host",
        "codex",
        "claude",
        "gemini",
        "opencode",
        "$HOME/AGENTS.md",
        "slotPath",
        "format",
        "opencode-json",
        "entry",
        "memoryPaths",
        "persistsAfterDisconnect",
        "refused",
    ] {
        assert!(
            help.contains(needle),
            "makakoo infect --help missing '{needle}':\n{help}"
        );
    }
}
