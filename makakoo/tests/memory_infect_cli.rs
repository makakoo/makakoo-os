//! End-to-end CLI tests for CW-4.1 confined memory-only infect, uninfect,
//! verify, durable revocation, ownership-safe byte-exact undo, OpenCode path
//! resolution, and CW-0.3 §3 refusals.
//!
//! Every test uses isolated temporary `HOME`, `MAKAKOO_HOME`, and `PATH`
//! directories and clears host override env vars so the real user environment
//! is never read or modified.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn makakoo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_makakoo"))
}

struct TestSandbox {
    _root: TempDir,
    home: PathBuf,
    makakoo_home: PathBuf,
    bin_dir: PathBuf,
    outside: PathBuf,
}

impl TestSandbox {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let canonical_root = fs::canonicalize(root.path()).unwrap();
        let home = canonical_root.join("home");
        let makakoo_home = canonical_root.join("makakoo");
        let bin_dir = canonical_root.join("bin");
        let outside = canonical_root.join("outside");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&makakoo_home).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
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
            .env_remove("XDG_CONFIG_HOME");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("failed to execute makakoo")
    }

    fn run_with_env(&self, args: &[&str], extra_env: &[(&str, &Path)]) -> Output {
        let mut c = self.cmd(args);
        for (k, v) in extra_env {
            c.env(k, v);
        }
        c.output().expect("failed to execute makakoo")
    }

    /// Seed a fake host executable on the isolated PATH.
    #[cfg(unix)]
    fn install_fake_binary(&self, name: &str) {
        let p = self.bin_dir.join(name);
        fs::write(&p, "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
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

// ═══════════════════════════════════════════════════════════════════════════
// 1. Scoping & absent host confinement
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn memory_only_codex_touches_only_codex_slot_and_leaves_everything_else_byte_identical() {
    let sb = TestSandbox::new();

    // Seed Codex (present) + Claude, Gemini, OpenCode + hooks + MCP + extension dirs + orphan v11 file.
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    let codex_cfg = sb.home.join(".codex/config.toml");
    fs::write(&codex_cfg, "model = \"gpt-5\"\n").unwrap();
    let codex_orphan = sb.home.join(".codex/instructions.md");
    fs::write(
        &codex_orphan,
        "<!-- harvey:infect-global START v11 -->\nold\n<!-- harvey:infect-global END -->\n",
    )
    .unwrap();

    fs::create_dir_all(sb.home.join(".claude/hooks")).unwrap();
    let claude_md = sb.home.join(".claude/CLAUDE.md");
    fs::write(&claude_md, "# Claude user rules\n").unwrap();
    let claude_json = sb.home.join(".claude.json");
    fs::write(&claude_json, "{\"mcpServers\": {}}\n").unwrap();
    let claude_hook = sb.home.join(".claude/hooks/harvey-gym-error.js");
    fs::write(&claude_hook, "// existing user hook\n").unwrap();

    fs::create_dir_all(sb.home.join(".gemini")).unwrap();
    let gemini_md = sb.home.join(".gemini/GEMINI.md");
    fs::write(&gemini_md, "# Gemini user rules\n").unwrap();
    let gemini_settings = sb.home.join(".gemini/settings.json");
    fs::write(&gemini_settings, "{}\n").unwrap();

    fs::create_dir_all(sb.home.join(".config/opencode")).unwrap();
    let opencode_json = sb.home.join(".config/opencode/opencode.json");
    fs::write(&opencode_json, "{\n  \"theme\": \"dark\"\n}\n").unwrap();

    // Extension host dirs (Continue + VSCode User on macOS/Linux).
    fs::create_dir_all(sb.home.join(".continue")).unwrap();
    let continue_cfg = sb.home.join(".continue/config.json");
    fs::write(&continue_cfg, "{\"models\":[]}\n").unwrap();
    let vscode_dir = if cfg!(target_os = "macos") {
        sb.home.join("Library/Application Support/Code/User")
    } else {
        sb.home.join(".config/Code/User")
    };
    fs::create_dir_all(&vscode_dir).unwrap();
    let copilot_md = vscode_dir.join("copilot-instructions.md");
    fs::write(&copilot_md, "# Copilot untouched\n").unwrap();

    // Snapshot every non-Codex-slot path before running.
    let tracked_untouched = [
        &codex_cfg,
        &codex_orphan,
        &claude_md,
        &claude_json,
        &claude_hook,
        &gemini_md,
        &gemini_settings,
        &opencode_json,
        &continue_cfg,
        &copilot_md,
    ];
    let before_bytes: Vec<Vec<u8>> = tracked_untouched
        .iter()
        .map(|p| fs::read(p).unwrap())
        .collect();

    let out = sb.run(&["infect", "--memory-only", "--host", "codex"]);
    let stdout = assert_ok(&out);
    assert!(stdout.contains("codex") && stdout.contains("installed"));

    // Codex slot MUST exist with memory-only pointer and zero persona text.
    let agents_md = sb.home.join("AGENTS.md");
    assert!(agents_md.exists());
    let agents_text = fs::read_to_string(&agents_md).unwrap();
    assert!(agents_text.contains("<!-- makakoo:infect-memory START v1 -->"));
    assert!(agents_text.contains("<!-- makakoo:infect-memory END -->"));
    assert!(!agents_text.to_ascii_lowercase().contains("harvey"));
    assert!(!agents_text.contains("sycophancy"));

    // Every unrelated file MUST be byte-identical before and after.
    for (path, before) in tracked_untouched.iter().zip(before_bytes.iter()) {
        let after = fs::read(path).unwrap();
        assert_eq!(
            &after,
            before,
            "unrelated file {} was modified by --memory-only --host codex",
            path.display()
        );
    }

    // No symlinks, no hooks created, no canonical global.md created, no absent hosts created.
    assert!(!sb.home.join(".codex/memory").exists());
    assert!(!sb.home.join(".gemini/hooks").exists());
    assert!(!sb.home.join(".gemini/skills").exists());
    assert!(!sb.home.join(".config/opencode/hooks").exists());
    assert!(!sb.home.join(".vibe").exists());
    assert!(!sb.home.join(".cursor").exists());
    assert!(!sb.home.join(".qwen").exists());
    assert!(!sb.makakoo_home.join("bootstrap/global.md").exists());
}

#[test]
fn absent_host_is_never_created() {
    let sb = TestSandbox::new();
    // Neither config dirs nor binaries exist for any host.
    let out = sb.run(&[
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
    ]);
    let stdout = assert_ok(&out);
    assert!(stdout.contains("absent"));

    assert!(!sb.home.join("AGENTS.md").exists());
    assert!(!sb.home.join(".codex").exists());
    assert!(!sb.home.join(".claude").exists());
    assert!(!sb.home.join(".gemini").exists());
    assert!(!sb.home.join(".config/opencode").exists());
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. OpenCode path resolution precedence (CW-0.3 risk 2)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn opencode_path_resolution_honors_env_precedence() {
    let sb = TestSandbox::new();
    let oc_cfg_dir = sb.home.join("custom-oc-cfg");
    let oc_cfg_file = oc_cfg_dir.join("my-opencode.json");
    let oc_home = sb.home.join("custom-oc-home");
    let xdg_dir = sb.home.join("custom-xdg");
    let default_dir = sb.home.join(".config/opencode");

    fs::create_dir_all(&oc_cfg_dir).unwrap();
    fs::write(&oc_cfg_file, "{}\n").unwrap();
    fs::create_dir_all(&oc_home).unwrap();
    fs::write(oc_home.join("opencode.json"), "{}\n").unwrap();
    fs::create_dir_all(xdg_dir.join("opencode")).unwrap();
    fs::write(xdg_dir.join("opencode/opencode.json"), "{}\n").unwrap();
    fs::create_dir_all(&default_dir).unwrap();
    fs::write(default_dir.join("opencode.json"), "{}\n").unwrap();

    // 1. OPENCODE_CONFIG wins over OPENCODE_HOME, XDG_CONFIG_HOME, and default.
    let out = sb.run_with_env(
        &["infect", "--memory-only", "--host", "opencode"],
        &[
            ("OPENCODE_CONFIG", &oc_cfg_file),
            ("OPENCODE_HOME", &oc_home),
            ("XDG_CONFIG_HOME", &xdg_dir),
        ],
    );
    assert_ok(&out);
    assert!(fs::read_to_string(&oc_cfg_file)
        .unwrap()
        .contains("[makakoo:infect-memory v1]"));
    assert_eq!(fs::read_to_string(oc_home.join("opencode.json")).unwrap(), "{}\n");
    assert_eq!(
        fs::read_to_string(xdg_dir.join("opencode/opencode.json")).unwrap(),
        "{}\n"
    );
    assert_eq!(
        fs::read_to_string(default_dir.join("opencode.json")).unwrap(),
        "{}\n"
    );

    // 2. OPENCODE_HOME wins over XDG_CONFIG_HOME and default.
    let out = sb.run_with_env(
        &["infect", "--memory-only", "--host", "opencode"],
        &[("OPENCODE_HOME", &oc_home), ("XDG_CONFIG_HOME", &xdg_dir)],
    );
    assert_ok(&out);
    assert!(fs::read_to_string(oc_home.join("opencode.json"))
        .unwrap()
        .contains("[makakoo:infect-memory v1]"));
    assert_eq!(
        fs::read_to_string(xdg_dir.join("opencode/opencode.json")).unwrap(),
        "{}\n"
    );

    // 3. XDG_CONFIG_HOME/opencode wins over ~/.config/opencode.
    let out = sb.run_with_env(
        &["infect", "--memory-only", "--host", "opencode"],
        &[("XDG_CONFIG_HOME", &xdg_dir)],
    );
    assert_ok(&out);
    assert!(fs::read_to_string(xdg_dir.join("opencode/opencode.json"))
        .unwrap()
        .contains("[makakoo:infect-memory v1]"));
    assert_eq!(
        fs::read_to_string(default_dir.join("opencode.json")).unwrap(),
        "{}\n"
    );

    // 4. Default ~/.config/opencode/opencode.json when no overrides set.
    let out = sb.run(&["infect", "--memory-only", "--host", "opencode"]);
    assert_ok(&out);
    assert!(fs::read_to_string(default_dir.join("opencode.json"))
        .unwrap()
        .contains("[makakoo:infect-memory v1]"));
}

// ═══════════════════════════════════════════════════════════════════════════
// 3. Ownership-safe, byte-exact undo (Markdown + OpenCode JSON)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn byte_exact_undo_for_untouched_markdown_and_opencode_json() {
    let sb = TestSandbox::new();
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    fs::create_dir_all(sb.home.join(".claude")).unwrap();
    fs::create_dir_all(sb.home.join(".gemini")).unwrap();
    fs::create_dir_all(sb.home.join(".config/opencode")).unwrap();

    // Pre-existing files with quirky formatting and non-default permissions.
    let agents_md = sb.home.join("AGENTS.md");
    let orig_agents = b"# Codex custom rules\nno-trailing-newline";
    fs::write(&agents_md, orig_agents).unwrap();

    let claude_md = sb.home.join(".claude/CLAUDE.md");
    let orig_claude = b"# Claude notes\r\nline 2\r\n";
    fs::write(&claude_md, orig_claude).unwrap();

    let opencode_json = sb.home.join(".config/opencode/opencode.json");
    let orig_opencode =
        b"{\n    \"z_custom\":   42,\n    \"theme\": \"dark\",\n    \"instructions\": [\n        \"local-guide.md\"\n    ]\n}\n";
    fs::write(&opencode_json, orig_opencode).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&opencode_json, fs::Permissions::from_mode(0o640)).unwrap();

    // Gemini slot does NOT exist yet (newly createdFile = true).
    let gemini_md = sb.home.join(".gemini/GEMINI.md");
    assert!(!gemini_md.exists());

    // Install across all 4 hosts.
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

    assert!(gemini_md.exists());

    // Verify all 4 are configured.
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
    for h in v_json["hosts"].as_array().unwrap() {
        assert_eq!(h["status"], "configured");
    }

    // Undo all 4 hosts.
    assert_ok(&sb.run(&[
        "uninfect",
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

    // Untouched pre-existing files MUST round-trip byte-for-byte.
    assert_eq!(fs::read(&agents_md).unwrap(), orig_agents);
    assert_eq!(fs::read(&claude_md).unwrap(), orig_claude);
    assert_eq!(fs::read(&opencode_json).unwrap(), orig_opencode);
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&opencode_json).unwrap().permissions().mode() & 0o777,
        0o640,
        "original file mode must be preserved across surgical edits and undo"
    );

    // Newly created file MUST be unlinked on untouched undo.
    assert!(!gemini_md.exists());
}

#[test]
fn undo_preserves_user_edits_elsewhere_and_conflicts_on_edited_owned_block() {
    let sb = TestSandbox::new();
    fs::create_dir_all(sb.home.join(".claude")).unwrap();
    fs::create_dir_all(sb.home.join(".config/opencode")).unwrap();

    let claude_md = sb.home.join(".claude/CLAUDE.md");
    fs::write(&claude_md, "# Initial\n").unwrap();
    let opencode_json = sb.home.join(".config/opencode/opencode.json");
    fs::write(&opencode_json, "{\n  \"theme\": \"dark\"\n}\n").unwrap();

    assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--host",
        "claude",
        "--host",
        "opencode",
    ]));

    // 1. User edits elsewhere in both files.
    let claude_after = fs::read_to_string(&claude_md).unwrap();
    fs::write(
        &claude_md,
        format!(
            "{}# Footer added by user\n",
            claude_after.replace("# Initial", "# Initial + edited header")
        ),
    )
    .unwrap();

    let oc_after = fs::read_to_string(&opencode_json).unwrap();
    fs::write(&opencode_json, oc_after.replace("\"dark\"", "\"solarized\"")).unwrap();

    // Undo removes ONLY Makakoo's entry and preserves user edits.
    assert_ok(&sb.run(&[
        "uninfect",
        "--memory-only",
        "--host",
        "claude",
        "--host",
        "opencode",
    ]));

    let claude_restored = fs::read_to_string(&claude_md).unwrap();
    assert!(claude_restored.contains("# Initial + edited header"));
    assert!(claude_restored.contains("# Footer added by user"));
    assert!(!claude_restored.contains("makakoo:infect-memory"));

    let oc_restored: Value =
        serde_json::from_str(&fs::read_to_string(&opencode_json).unwrap()).unwrap();
    assert_eq!(oc_restored["theme"], "solarized");
    assert!(oc_restored.get("instructions").is_none());

    // 2. Re-infect both, then user edits INSIDE our owned block/entry -> CONFLICT.
    assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--host",
        "claude",
        "--host",
        "opencode",
    ]));

    let claude_tampered = fs::read_to_string(&claude_md)
        .unwrap()
        .replace("Cross-session shared memory", "USER CUSTOMIZED THIS LINE");
    fs::write(&claude_md, &claude_tampered).unwrap();

    let oc_tampered = fs::read_to_string(&opencode_json)
        .unwrap()
        .replace("Makakoo Shared Memory.", "USER EDITED ENTRY.");
    fs::write(&opencode_json, &oc_tampered).unwrap();

    // Verify reports conflict for both.
    let v_out = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--json",
        "--host",
        "claude",
        "--host",
        "opencode",
    ]);
    assert_eq!(v_out.status.code(), Some(1));
    let v_json: Value = serde_json::from_slice(&v_out.stdout).unwrap();
    for h in v_json["hosts"].as_array().unwrap() {
        assert_eq!(h["status"], "conflict");
    }

    // Uninfect MUST refuse to modify either file, exit 1, and still record revocation.
    let u_out = sb.run(&[
        "uninfect",
        "--memory-only",
        "--host",
        "claude",
        "--host",
        "opencode",
    ]);
    assert_eq!(u_out.status.code(), Some(1));
    let u_stdout = String::from_utf8_lossy(&u_out.stdout);
    assert!(u_stdout.contains("conflict"));
    assert_eq!(fs::read_to_string(&claude_md).unwrap(), claude_tampered);
    assert_eq!(fs::read_to_string(&opencode_json).unwrap(), oc_tampered);

    // State file still records both hosts revoked despite conflict.
    let state: Value = serde_json::from_str(
        &fs::read_to_string(sb.makakoo_home.join("state/memory-infect.json")).unwrap(),
    )
    .unwrap();
    assert!(state["revocations"].get("claude").is_some());
    assert!(state["revocations"].get("opencode").is_some());
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. Durable revocation honored by `infect --global` and watchdog across relaunch
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn revoked_host_is_not_readded_by_global_infect_or_watchdog_after_relaunch() {
    let sb = TestSandbox::new();
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    fs::create_dir_all(sb.home.join(".claude")).unwrap();
    fs::create_dir_all(sb.makakoo_home.join("data/auto-memory")).unwrap();

    // Install memory-only on codex, then revoke it via uninfect.
    assert_ok(&sb.run(&["infect", "--memory-only", "--host", "codex"]));
    assert!(sb.home.join("AGENTS.md").exists());

    assert_ok(&sb.run(&["uninfect", "--memory-only", "--host", "codex"]));
    assert!(!sb.home.join("AGENTS.md").exists());

    // State file exists under MAKAKOO_HOME with mode 0600.
    let state_path = sb.makakoo_home.join("state/memory-infect.json");
    assert!(state_path.exists());
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Simulate relaunch: fresh subprocess runs `makakoo infect --global`.
    let _global_out = sb.run(&["infect", "--global"]);

    // Codex MUST NOT have its memory slot, model_instructions_file, or memory symlink re-added.
    assert!(
        !sb.home.join("AGENTS.md").exists(),
        "infect --global re-created revoked codex AGENTS.md"
    );
    assert!(
        !sb.home.join(".codex/memory").exists(),
        "infect --global created memory symlink for revoked codex"
    );
    if sb.home.join(".codex/config.toml").exists() {
        let toml_text = fs::read_to_string(sb.home.join(".codex/config.toml")).unwrap();
        assert!(
            !toml_text.contains("model_instructions_file"),
            "infect --global injected model_instructions_file for revoked codex: {toml_text}"
        );
    }

    // Meanwhile a non-revoked host (claude) WAS infected by `infect --global`.
    assert!(sb.home.join(".claude/CLAUDE.md").exists());

    // Run watchdog.py in a fresh Python subprocess against the real makakoo binary.
    let watchdog_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("plugins-core/watchdog-infect/watchdog.py");
    if watchdog_script.exists() {
        let py_out = Command::new("python3")
            .arg(&watchdog_script)
            .env("HOME", &sb.home)
            .env("MAKAKOO_HOME", &sb.makakoo_home)
            .env("HARVEY_HOME", &sb.makakoo_home)
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin",
                    makakoo_bin().parent().unwrap().display()
                ),
            )
            .output()
            .expect("failed to execute watchdog.py");
        assert!(
            py_out.status.code() == Some(0) || py_out.status.code() == Some(1),
            "watchdog crashed: {:?}",
            py_out
        );
        // After watchdog heal, revoked codex STILL has no memory block or symlink.
        assert!(
            !sb.home.join("AGENTS.md").exists(),
            "watchdog re-added AGENTS.md for revoked codex"
        );
        assert!(!sb.home.join(".codex/memory").exists());
    }

    // Only an explicit `infect --memory-only --host codex` clears the revocation.
    assert_ok(&sb.run(&["infect", "--memory-only", "--host", "codex"]));
    assert!(sb.home.join("AGENTS.md").exists());
    let state_after: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert!(state_after["revocations"].get("codex").is_none());
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. Refusals: malformed files, FIFO, symlinks outside approved roots
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn refuses_malformed_json_and_malformed_markdown_markers_without_writing() {
    let sb = TestSandbox::new();
    fs::create_dir_all(sb.home.join(".config/opencode")).unwrap();
    fs::create_dir_all(sb.home.join(".claude")).unwrap();
    fs::create_dir_all(sb.home.join(".gemini")).unwrap();

    let bad_json = sb.home.join(".config/opencode/opencode.json");
    let bad_json_bytes = b"{ not valid json !!!";
    fs::write(&bad_json, bad_json_bytes).unwrap();

    let bad_md_unpaired = sb.home.join(".claude/CLAUDE.md");
    let bad_md_unpaired_bytes = b"# User\n<!-- makakoo:infect-memory START v1 -->\nunclosed\n";
    fs::write(&bad_md_unpaired, bad_md_unpaired_bytes).unwrap();

    let bad_md_dup = sb.home.join(".gemini/GEMINI.md");
    let bad_md_dup_bytes = b"<!-- makakoo:infect-memory START v1 -->\na\n<!-- makakoo:infect-memory END -->\n<!-- makakoo:infect-memory START v1 -->\nb\n<!-- makakoo:infect-memory END -->\n";
    fs::write(&bad_md_dup, bad_md_dup_bytes).unwrap();

    let out = sb.run(&[
        "infect",
        "--memory-only",
        "--host",
        "opencode",
        "--host",
        "claude",
        "--host",
        "gemini",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("refused"));

    assert_eq!(fs::read(&bad_json).unwrap(), bad_json_bytes);
    assert_eq!(fs::read(&bad_md_unpaired).unwrap(), bad_md_unpaired_bytes);
    assert_eq!(fs::read(&bad_md_dup).unwrap(), bad_md_dup_bytes);
}

#[cfg(unix)]
#[test]
fn refuses_fifo_and_symlinks_outside_approved_roots_without_blocking_or_writing() {
    let sb = TestSandbox::new();
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    fs::create_dir_all(sb.home.join(".claude")).unwrap();
    fs::create_dir_all(sb.home.join(".gemini")).unwrap();
    fs::create_dir_all(sb.home.join(".config/opencode")).unwrap();

    // 1. FIFO at ~/AGENTS.md (must refuse immediately, never hang on open!).
    let fifo_path = sb.home.join("AGENTS.md");
    let fifo_c = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
    let rc = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed");

    // 2. Leaf symlink outside approved roots for Claude.
    let outside_claude = sb.outside.join("victim-claude.md");
    fs::write(&outside_claude, "DO NOT TOUCH\n").unwrap();
    std::os::unix::fs::symlink(&outside_claude, sb.home.join(".claude/CLAUDE.md")).unwrap();

    // 3. Parent directory symlink outside approved roots for Gemini.
    fs::remove_dir(sb.home.join(".gemini")).unwrap();
    let outside_gemini_dir = sb.outside.join("victim-gemini");
    fs::create_dir_all(&outside_gemini_dir).unwrap();
    std::os::unix::fs::symlink(&outside_gemini_dir, sb.home.join(".gemini")).unwrap();

    // 4. Dangling symlink for OpenCode.
    std::os::unix::fs::symlink(
        sb.outside.join("does-not-exist.json"),
        sb.home.join(".config/opencode/opencode.json"),
    )
    .unwrap();

    let out = sb.run(&[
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
    ]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("non-regular"), "expected FIFO refusal: {stdout}");
    assert!(
        stdout.contains("outside approved roots"),
        "expected symlink refusal: {stdout}"
    );
    assert!(
        stdout.contains("dangling symlink"),
        "expected dangling symlink refusal: {stdout}"
    );

    // Outside targets remain untouched.
    assert_eq!(fs::read_to_string(&outside_claude).unwrap(), "DO NOT TOUCH\n");
    assert!(!outside_gemini_dir.join("GEMINI.md").exists());
    assert!(!sb.outside.join("does-not-exist.json").exists());
}

// ═══════════════════════════════════════════════════════════════════════════
// 6. Verify is strictly read-only & reports configured/missing/conflict/not-owned
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn verify_is_strictly_read_only_and_reports_all_four_statuses() {
    let sb = TestSandbox::new();
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    fs::create_dir_all(sb.home.join(".claude")).unwrap();
    fs::create_dir_all(sb.home.join(".gemini")).unwrap();
    fs::create_dir_all(sb.home.join(".config/opencode")).unwrap();

    // codex -> configured (owned & untouched)
    assert_ok(&sb.run(&["infect", "--memory-only", "--host", "codex"]));

    // claude -> conflict (owned then edited by user)
    assert_ok(&sb.run(&["infect", "--memory-only", "--host", "claude"]));
    let claude_md = sb.home.join(".claude/CLAUDE.md");
    let tampered = fs::read_to_string(&claude_md)
        .unwrap()
        .replace("makakoo sync", "custom-sync");
    fs::write(&claude_md, tampered).unwrap();

    // gemini -> not-owned (pre-existing block with no ledger entry)
    fs::write(
        sb.home.join(".gemini/GEMINI.md"),
        "<!-- makakoo:infect-memory START v1 -->\nunmanaged\n<!-- makakoo:infect-memory END -->\n",
    )
    .unwrap();

    // opencode -> missing (valid config file with no memory block)
    fs::write(
        sb.home.join(".config/opencode/opencode.json"),
        "{\"theme\":\"dark\"}\n",
    )
    .unwrap();

    let home_before = snapshot_tree(&sb.home);
    let mh_before = snapshot_tree(&sb.makakoo_home);

    let out = sb.run(&[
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
    ]);
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["clean"], false);

    let statuses: BTreeMap<String, String> = v["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["host"].as_str().unwrap().to_string(),
                h["status"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(statuses.get("codex").map(String::as_str), Some("configured"));
    assert_eq!(statuses.get("claude").map(String::as_str), Some("conflict"));
    assert_eq!(statuses.get("gemini").map(String::as_str), Some("not-owned"));
    assert_eq!(statuses.get("opencode").map(String::as_str), Some("missing"));

    // Read-only invariant: zero changes anywhere in HOME or MAKAKOO_HOME.
    assert_eq!(snapshot_tree(&sb.home), home_before);
    assert_eq!(snapshot_tree(&sb.makakoo_home), mh_before);
}

#[test]
fn verify_on_fresh_home_creates_no_state_or_lock_files() {
    let sb = TestSandbox::new();
    let home_before = snapshot_tree(&sb.home);
    let mh_before = snapshot_tree(&sb.makakoo_home);

    let out = sb.run(&[
        "infect",
        "--memory-only",
        "--verify",
        "--host",
        "codex",
        "--host",
        "claude",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(snapshot_tree(&sb.home), home_before);
    assert_eq!(snapshot_tree(&sb.makakoo_home), mh_before);
}

// ═══════════════════════════════════════════════════════════════════════════
// 7. No hardcoded /Users/ paths & CLI flag validation
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(unix)]
#[test]
fn built_memory_pointers_contain_no_hardcoded_user_path_when_rooted_in_tmp() {
    let sb = TestSandbox::new();
    // On macOS TempDir lives under /private/var/folders/..., never /Users/.
    assert!(
        !sb.home.to_string_lossy().contains("/Users/"),
        "test sandbox unexpectedly under /Users/: {}",
        sb.home.display()
    );
    sb.install_fake_binary("codex");
    sb.install_fake_binary("opencode");

    assert_ok(&sb.run(&[
        "infect",
        "--memory-only",
        "--host",
        "codex",
        "--host",
        "opencode",
    ]));

    let codex_md = fs::read_to_string(sb.home.join("AGENTS.md")).unwrap();
    let oc_json = fs::read_to_string(sb.home.join(".config/opencode/opencode.json")).unwrap();
    for content in [&codex_md, &oc_json] {
        assert!(
            !content.contains("/Users/"),
            "hardcoded /Users/ path found in built pointer:\n{content}"
        );
        assert!(
            !content.to_ascii_lowercase().contains("sebastian"),
            "hardcoded username found in built pointer:\n{content}"
        );
        assert!(
            !content.to_ascii_lowercase().contains("harvey"),
            "persona leaked into memory-only pointer:\n{content}"
        );
    }
}

#[test]
fn cli_flag_validation_rejects_invalid_memory_only_combinations() {
    let sb = TestSandbox::new();

    // --memory-only without --host
    assert_eq!(sb.run(&["infect", "--memory-only"]).status.code(), Some(2));
    // --host without --memory-only
    assert_eq!(sb.run(&["infect", "--host", "codex"]).status.code(), Some(2));
    // unsupported host (e.g. opencode2 or unknown)
    assert_eq!(
        sb.run(&["infect", "--memory-only", "--host", "opencode2"])
            .status
            .code(),
        Some(2)
    );
    // --memory-only combined with --global
    assert_eq!(
        sb.run(&["infect", "--memory-only", "--global", "--host", "codex"])
            .status
            .code(),
        Some(2)
    );
    // uninfect --memory-only without --host
    assert_eq!(sb.run(&["uninfect", "--memory-only"]).status.code(), Some(2));
    // uninfect --memory-only with --target
    assert_eq!(
        sb.run(&[
            "uninfect",
            "--memory-only",
            "--host",
            "codex",
            "--target",
            "codex"
        ])
        .status
        .code(),
        Some(2)
    );
}

#[cfg(unix)]
#[test]
fn cli_recovers_dead_owner_per_file_lock() {
    let sb = TestSandbox::new();
    fs::create_dir_all(sb.home.join(".codex")).unwrap();
    let agents_md = sb.home.join("AGENTS.md");
    fs::write(&agents_md, "# Existing\n").unwrap();

    // Obtain a guaranteed-dead PID by spawning and reaping a trivial child.
    let mut child = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
    let dead_pid = child.id();
    let _ = child.wait();

    // Determine current hostname matching libc::gethostname.
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    assert_eq!(rc, 0);
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let host_id = String::from_utf8_lossy(&buf[..end]).trim().to_string();

    let real_agents = fs::canonicalize(&agents_md).unwrap();
    let lock_key = sha256_bytes(real_agents.to_string_lossy().as_bytes());
    let lock_dir = sb.makakoo_home.join("state/locks");
    fs::create_dir_all(&lock_dir).unwrap();
    let lock_path = lock_dir.join(format!("{lock_key}.lock"));
    let stale = serde_json::json!({
        "hostIdentity": host_id,
        "pid": dead_pid,
        "processStartIdentity": "stale-start-identity",
        "token": "dead-cli-token",
        "acquiredAt": "2026-12-02T00:00:00Z"
    });
    fs::write(&lock_path, serde_json::to_vec(&stale).unwrap()).unwrap();

    assert_ok(&sb.run(&["infect", "--memory-only", "--host", "codex"]));
    assert!(fs::read_to_string(&agents_md)
        .unwrap()
        .contains("<!-- makakoo:infect-memory START v1 -->"));
    assert!(
        !lock_path.exists(),
        "recovered lock file must be cleaned up after completion"
    );
}
