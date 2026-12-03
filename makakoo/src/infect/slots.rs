//! CLI slot definitions — the 7 global config files that the infect system
//! writes the Makakoo bootstrap block into.
//!
//! Paths mirror `core/orchestration/infect_global.py` exactly so the Rust
//! rewrite and the Python implementation can operate on the same files
//! without fighting over format. Bootstrap version is currently **v12**;
//! the regex `BLOCK_RE` still matches any prior version so the rewrite
//! will upgrade older blocks in place on the next run.

use std::path::PathBuf;

/// Marker version used by the Rust rewrite. Every material change to the
/// bootstrap body bumps this — anything older is considered stale and will
/// be replaced in place on next `makakoo infect`.
///
/// v12 (2026-04-25): pointer pattern. Each slot now holds a ~15-line
///   pointer to `$MAKAKOO_HOME/bootstrap/global.md` instead of a 200-line
///   copy of the bootstrap. Edit the canonical file once, every CLI sees
///   the new content next session — no re-infect needed for content edits.
///   Codex slot moved from `.codex/instructions.md` to `AGENTS.md` so it
///   actually gets read by modern Codex CLI (it walks up looking for
///   AGENTS.md and never reads .codex/instructions.md by default).
/// v11 (2026-04-20): harvey-os/ references stripped — bootstrap now
///   points at `harvey skill info`/`$MAKAKOO_HOME/config/persona.json`
///   and kernel commands instead of python module paths inside
///   `harvey-os/core/`. Phase 4 of SPRINT-KILL-HARVEYOS-PYTHONPATH.
/// v10 (2026-04-20): describe-vs-ingest dichotomy + rate-limit rule.
pub const BLOCK_VERSION: &str = "12";

/// Start marker written to every markdown slot. Keeps the legacy
/// `harvey:infect-global` prefix so old installations with v8 blocks are
/// matched by the upgrade regex and replaced — do NOT rename this to
/// `makakoo:infect-global` without also teaching [`crate::infect::writer`]
/// to find both.
pub const BLOCK_START: &str = "<!-- harvey:infect-global START v12 -->";

/// End marker — the version is NOT included in the end marker (mirrors
/// Python) so the upgrade regex can match any prior version cleanly.
pub const BLOCK_END: &str = "<!-- harvey:infect-global END -->";

/// JSON-tag prefix used by the OpenCode slot, which stores the bootstrap as
/// an entry inside `instructions: [...]` rather than as a fenced block.
pub const JSON_TAG_PREFIX: &str = "[harvey:infect-global v12]";

/// Fingerprint checked against the first 40 characters of each entry in
/// the opencode `instructions` array to locate the prior bootstrap.
pub const JSON_TAG_FINGERPRINT: &str = "[harvey:infect-global";

/// Marker version used by confined `--memory-only` infect blocks.
pub const MEMORY_BLOCK_VERSION: &str = "1";

/// Start marker written to markdown slots by `makakoo infect --memory-only`.
pub const MEMORY_BLOCK_START: &str = "<!-- makakoo:infect-memory START v1 -->";

/// End marker written to markdown slots by `makakoo infect --memory-only`.
pub const MEMORY_BLOCK_END: &str = "<!-- makakoo:infect-memory END -->";

/// Ledger block identifier for markdown memory-only slots.
pub const MEMORY_MARKDOWN_BLOCK_ID: &str = "block:makakoo:infect-memory";

/// Tag prefix for legacy CW-4.1 OpenCode `/instructions` prose entries.
pub const MEMORY_JSON_TAG_PREFIX: &str = "[makakoo:infect-memory v1]";

/// Fingerprint prefix used to locate legacy CW-4.1 memory-only OpenCode entries.
pub const MEMORY_JSON_TAG_FINGERPRINT: &str = "[makakoo:infect-memory";

/// Legacy CW-4.1 ledger entry key for OpenCode JSON memory-only slots (migrated on re-infect).
pub const MEMORY_OPENCODE_LEGACY_BLOCK_ID: &str = "/instructions[tag=makakoo:infect-memory]";

/// Ledger entry key for OpenCode JSON memory-only slots referencing
/// `$MAKAKOO_HOME/bootstrap/memory-instructions.md` by exact absolute path.
pub const MEMORY_OPENCODE_BLOCK_ID: &str = "/instructions[makakoo:memory-instructions]";

/// Ledger entry key for the owned generated OpenCode instruction file at
/// `$MAKAKOO_HOME/bootstrap/memory-instructions.md`.
pub const MEMORY_INSTRUCTIONS_FILE_BLOCK_ID: &str = "file:makakoo:memory-instructions";

/// Reason code emitted for Codex under Decision D15 (Codex memory is out of v1).
pub const CODEX_UNSUPPORTED_REASON: &str = "codex-global-slot-not-loaded";

/// Expand a leading `~/` (and `~\` on Windows) against an explicit `home`
/// directory without reading process-global environment variables.
pub fn expand_tilde_against(path: &std::path::Path, home: &std::path::Path) -> PathBuf {
    expand_tilde_against_mode(path, home, cfg!(windows))
}

/// Core tilde expander parameterized by `windows_separators` so Windows `~\`
/// and mixed-separator normalization can be unit-tested on every host OS.
pub(crate) fn expand_tilde_against_mode(
    path: &std::path::Path,
    home: &std::path::Path,
    windows_separators: bool,
) -> PathBuf {
    if let Some(s) = path.to_str() {
        if s == "~" {
            return home.to_path_buf();
        }
        if windows_separators {
            if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
                let mut out = home.to_path_buf();
                for part in rest.split(['/', '\\']).filter(|p| !p.is_empty()) {
                    out.push(part);
                }
                return out;
            }
        } else if let Some(rest) = s.strip_prefix("~/") {
            return home.join(rest);
        }
    }
    path.to_path_buf()
}

/// Resolve the OpenCode config file path following the unified precedence:
/// `OPENCODE_CONFIG` -> `OPENCODE_HOME` -> `XDG_CONFIG_HOME/opencode` -> `~/.config/opencode`.
pub fn resolve_opencode_config_path(
    home: &std::path::Path,
    opencode_config: Option<&std::path::Path>,
    opencode_home: Option<&std::path::Path>,
    xdg_config_home: Option<&std::path::Path>,
) -> PathBuf {
    if let Some(cfg) = opencode_config.filter(|p| !p.as_os_str().is_empty()) {
        return expand_tilde_against(cfg, home);
    }
    if let Some(oc_home) = opencode_home.filter(|p| !p.as_os_str().is_empty()) {
        return expand_tilde_against(oc_home, home).join("opencode.json");
    }
    if let Some(xdg) = xdg_config_home.filter(|p| !p.as_os_str().is_empty() && p.is_absolute()) {
        return xdg.join("opencode").join("opencode.json");
    }
    home.join(".config").join("opencode").join("opencode.json")
}

/// How a slot serializes the bootstrap on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotFormat {
    /// Fenced markdown block with `<!-- harvey:infect-global START/END -->`
    /// markers. Most slots use this.
    Markdown,
    /// JSON file with a top-level `instructions: []` array; the bootstrap
    /// is stored as a tagged string entry in that array.
    OpencodeJson,
    /// YAML file with structure `version: 1, agent: { name, extend,
    /// system_prompt_args: { ROLE_ADDITIONAL: <bootstrap> } }`. Used by
    /// Kimi (`@moonshotai/kimi-cli`). The bootstrap occupies the
    /// `ROLE_ADDITIONAL` field exclusively — it's the slot's canonical
    /// home, written and read by Makakoo. Other agent fields (`name`,
    /// `extend`) are preserved on rewrites; new ones the user adds
    /// (e.g. `model`, `when_to_use`) survive intact.
    KimiYaml,
}

/// One CLI global-config slot. Paths are relative to `$HOME` — use
/// [`crate::infect::writer::expand_tilde`] to get an absolute path.
#[derive(Debug, Clone)]
pub struct CliSlot {
    /// Short human name — `claude`, `gemini`, `codex`, …
    pub name: &'static str,
    /// Path template relative to `$HOME`, POSIX-style.
    pub rel_path: &'static str,
    /// Serialization format for this slot.
    pub format: SlotFormat,
}

impl CliSlot {
    /// Absolute path for this slot under the given `$HOME`.
    pub fn absolute(&self, home: &std::path::Path) -> PathBuf {
        home.join(self.rel_path)
    }
}

/// Canonical 8-slot list (v0.2 B.1: pi added 2026-04-21). Verified against
/// `plugins-core/lib-harvey-core/src/core/orchestration/infect_global.py::SLOTS`.
pub const SLOTS: &[CliSlot] = &[
    CliSlot {
        name: "claude",
        rel_path: ".claude/CLAUDE.md",
        format: SlotFormat::Markdown,
    },
    CliSlot {
        name: "gemini",
        rel_path: ".gemini/GEMINI.md",
        format: SlotFormat::Markdown,
    },
    // Codex: modern Codex CLI walks up from cwd looking for AGENTS.md
    // files at "/", in "~", and in git repos (its own docs verbatim). It
    // does NOT read `.codex/instructions.md` unless `model_instructions_file`
    // is explicitly set in `~/.codex/config.toml` — which we do not require
    // users to configure. So the codex slot is the home-level `~/AGENTS.md`.
    // The infect writer upserts a marker-bracketed block, so any pre-existing
    // ~/AGENTS.md content (e.g. tytus instructions) is preserved alongside.
    // Bug fixed 2026-04-25 — codex previously wrote to .codex/instructions.md
    // and Codex never picked it up: identity stayed "Codex", not "Harvey".
    CliSlot {
        name: "codex",
        rel_path: "AGENTS.md",
        format: SlotFormat::Markdown,
    },
    CliSlot {
        name: "opencode",
        rel_path: ".config/opencode/opencode.json",
        format: SlotFormat::OpencodeJson,
    },
    CliSlot {
        name: "vibe",
        rel_path: ".vibe/instructions.md",
        format: SlotFormat::Markdown,
    },
    CliSlot {
        name: "cursor",
        rel_path: ".cursor/rules.md",
        format: SlotFormat::Markdown,
    },
    CliSlot {
        name: "qwen",
        rel_path: ".qwen/QWEN.md",
        format: SlotFormat::Markdown,
    },
    // pi (badlogic/pi-mono) — 8th host, added in v0.2 Phase B.1.
    // Bootstrap lives at `.pi/AGENTS.md`, memory is symlinked to the
    // shared auto-memory dir alongside every other slot via
    // `infect::memory::sync_slot_memory_symlink`.
    CliSlot {
        name: "pi",
        rel_path: ".pi/AGENTS.md",
        format: SlotFormat::Markdown,
    },
    // Kimi (moonshotai/kimi-cli) — 9th host, added 2026-05-01. Kimi's
    // global config slot is a YAML file at ~/.kimi/agents/makakoo/agent.yaml
    // following the pi-style "named agent" pattern. The bootstrap lives
    // under `agent.system_prompt_args.ROLE_ADDITIONAL` as a multi-line
    // string with the same `<!-- harvey:infect-global START/END -->`
    // markers used by markdown slots. Other agent fields (model,
    // when_to_use) are preserved on rewrites.
    CliSlot {
        name: "kimi",
        rel_path: ".kimi/agents/makakoo/agent.yaml",
        format: SlotFormat::KimiYaml,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nine_slots_match_python() {
        assert_eq!(SLOTS.len(), 9);
        let names: Vec<&str> = SLOTS.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec!["claude", "gemini", "codex", "opencode", "vibe", "cursor", "qwen", "pi", "kimi"]
        );
    }

    #[test]
    fn kimi_slot_targets_agent_yaml() {
        let kimi = SLOTS
            .iter()
            .find(|s| s.name == "kimi")
            .expect("kimi slot must exist in the 9-slot list");
        assert_eq!(kimi.rel_path, ".kimi/agents/makakoo/agent.yaml");
        assert!(matches!(kimi.format, SlotFormat::KimiYaml));
    }

    #[test]
    fn pi_slot_targets_agents_md() {
        let pi = SLOTS
            .iter()
            .find(|s| s.name == "pi")
            .expect("pi slot must exist in the 8-slot list");
        assert_eq!(pi.rel_path, ".pi/AGENTS.md");
        assert!(matches!(pi.format, SlotFormat::Markdown));
    }

    #[test]
    fn opencode_is_json_kimi_is_yaml_others_are_markdown() {
        for slot in SLOTS {
            match slot.name {
                "opencode" => assert_eq!(slot.format, SlotFormat::OpencodeJson),
                "kimi" => assert_eq!(slot.format, SlotFormat::KimiYaml),
                _ => assert_eq!(slot.format, SlotFormat::Markdown),
            }
        }
    }

    #[test]
    fn markers_versioned_to_v12() {
        assert_eq!(BLOCK_VERSION, "12");
        assert!(BLOCK_START.contains("v12"));
        assert!(JSON_TAG_PREFIX.contains("v12"));
        // END marker intentionally has no version — it matches any prior version.
        assert!(!BLOCK_END.contains("v12"));
        assert!(!BLOCK_END.contains("v11"));
    }

    #[test]
    fn codex_slot_targets_home_agents_md() {
        // 2026-04-25 regression — codex previously wrote to
        // `.codex/instructions.md` which modern Codex CLI does not read.
        // The slot must point at `AGENTS.md` at HOME, which Codex walks
        // up from cwd to find natively.
        let codex = SLOTS
            .iter()
            .find(|s| s.name == "codex")
            .expect("codex slot must exist");
        assert_eq!(codex.rel_path, "AGENTS.md");
        assert!(matches!(codex.format, SlotFormat::Markdown));
    }

    #[test]
    fn opencode_path_resolution_follows_precedence() {
        use std::path::Path;
        // Absolute on every platform ("/tmp/..." has no drive letter on Windows,
        // so it is relative there and XDG rules would rightly ignore it).
        let root = if cfg!(windows) {
            PathBuf::from(r"C:\tmp")
        } else {
            PathBuf::from("/tmp")
        };
        let home = root.join("test-home");
        let xdg = root.join("xdg");
        let oc_home = root.join("oc-home");
        let oc_cfg = root.join("custom").join("oc.json");
        let default_cfg = home.join(".config").join("opencode").join("opencode.json");

        assert_eq!(
            resolve_opencode_config_path(&home, Some(&oc_cfg), Some(&oc_home), Some(&xdg)),
            oc_cfg
        );
        assert_eq!(
            resolve_opencode_config_path(&home, None, Some(&oc_home), Some(&xdg)),
            oc_home.join("opencode.json")
        );
        assert_eq!(
            resolve_opencode_config_path(&home, None, None, Some(&xdg)),
            xdg.join("opencode").join("opencode.json")
        );
        // Relative XDG_CONFIG_HOME is ignored per XDG Base Directory Specification.
        assert_eq!(
            resolve_opencode_config_path(&home, None, None, Some(Path::new("relative/xdg"))),
            default_cfg
        );
        assert_eq!(
            resolve_opencode_config_path(&home, None, None, None),
            default_cfg
        );
    }

    #[test]
    fn windows_tilde_expansion_handles_backslash_and_avoids_mixed_separators() {
        use std::path::Path;
        let home = if cfg!(windows) {
            PathBuf::from(r"C:\Users\alice")
        } else {
            PathBuf::from("/Users/alice")
        };

        // Windows-style mode normalizes both `~/` and `~\` into component-joined paths.
        assert_eq!(expand_tilde_against_mode(Path::new("~"), &home, true), home);
        assert_eq!(
            expand_tilde_against_mode(Path::new(r"~\.claude-work"), &home, true),
            home.join(".claude-work")
        );
        assert_eq!(
            expand_tilde_against_mode(Path::new("~/custom/opencode.json"), &home, true),
            home.join("custom").join("opencode.json")
        );
        assert_eq!(
            expand_tilde_against_mode(Path::new(r"~\custom\opencode.json"), &home, true),
            home.join("custom").join("opencode.json")
        );

        // On Windows, verify no `/` separator sneaks into tilde-expanded paths.
        #[cfg(windows)]
        {
            let expanded = expand_tilde_against(Path::new("~/custom/opencode.json"), &home);
            assert!(
                !expanded.to_string_lossy().contains('/'),
                "Windows path must not mix forward slashes: {}",
                expanded.display()
            );
        }

        // Unix mode expands `~/` and leaves `~\...` untouched as a literal name.
        assert_eq!(
            expand_tilde_against_mode(Path::new("~/custom/opencode.json"), &home, false),
            home.join("custom/opencode.json")
        );
        assert_eq!(
            expand_tilde_against_mode(Path::new(r"~\literal"), &home, false),
            PathBuf::from(r"~\literal")
        );
    }
}
