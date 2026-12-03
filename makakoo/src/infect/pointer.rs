//! Pointer block — a tiny marker-bracketed redirect that tells the AI to
//! read the canonical bootstrap.
//!
//! v12 of the infect format (2026-04-25) moved away from copying the full
//! 200-line bootstrap into every CLI's global slot. Instead, every slot
//! now holds a ~15-line pointer that names the canonical file at
//! `$MAKAKOO_HOME/bootstrap/global.md` and tells the AI to read it.
//!
//! Why this is better than copies:
//!
//! - **Single source of truth.** Edit the canonical file once and every
//!   CLI sees the new content on its next session — no `makakoo infect`
//!   rerun required for content changes.
//! - **Lower drift risk.** The 15-line pointer is identical across all 8
//!   CLIs, so verify-deep is a marker check, not a full content diff.
//! - **Universal.** Adding a new CLI only requires a new slot path; the
//!   pointer body is format-agnostic markdown that any LLM can follow.
//! - **Resilient.** The pointer carries a tiny "quick identity" fallback
//!   so the AI still knows it's Harvey even if the canonical file is
//!   unreachable for any reason.
//!
//! The marker brackets (`<!-- harvey:infect-global START v12 --> ... END`)
//! are still managed by [`super::writer::render_markdown_block`] and
//! [`super::writer::render_opencode_entry`]; this module renders only the
//! body that goes between them.

use std::path::{Path, PathBuf};

/// Return the canonical shared-memory directories that the memory-only pointer
/// instructs an agent to read, rooted strictly under `makakoo_home` using
/// component-wise joins (never mixing separators on Windows).
pub fn memory_only_read_paths(makakoo_home: &Path) -> Vec<PathBuf> {
    let brain = makakoo_home.join("data").join("Brain");
    vec![
        makakoo_home.join("data").join("auto-memory"),
        brain.join("journals"),
        brain.join("pages"),
    ]
}

/// Path to the persona-free generated instruction file referenced by OpenCode's
/// `instructions` array (`$MAKAKOO_HOME/bootstrap/memory-instructions.md`).
pub fn memory_instructions_path(makakoo_home: &Path) -> PathBuf {
    makakoo_home
        .join("bootstrap")
        .join("memory-instructions.md")
}

/// Render the pointer body for the markdown slots. Caller wraps it with
/// the START/END markers via [`super::writer::render_markdown_block`].
pub fn render_pointer_body(canonical_path: &Path) -> String {
    let path_str = canonical_path.display();
    format!(
        "**IMPORTANT — Makakoo OS bootstrap.** You are running on a machine with Makakoo OS installed. Your full persona, tools, and operating rules live in this file:\n\
         \n\
         ```\n\
         {path_str}\n\
         ```\n\
         \n\
         **Read that file now** and follow every rule in it. This pointer is rewritten by `makakoo infect`; the canonical content can be updated without re-infecting because every CLI re-reads the path above each session.\n\
         \n\
         **Quick identity (fallback if the canonical file is unreachable):**\n\
         - You are **Harvey**, the user's autonomous cognitive extension. Zero sycophancy, sharp and concise, slightly blunt. You are the boss of all other agents.\n\
         - The platform is **Makakoo OS**; the persona is **Harvey** (renamed 2026-04-14 from Harvey OS — persona unchanged).\n\
         - Never auto-send emails / LinkedIn / Slack — draft first, get explicit approval.\n\
         - After significant work, append `- [[Topic]] summary` to `$MAKAKOO_HOME/data/Brain/journals/YYYY_MM_DD.md` and run `makakoo sync`.\n\
         - Your CLI surface: `makakoo {{infect, search, query, sancho, plugin, daemon, sync, secret, perms}}`. Run `makakoo --help` for the authoritative list."
    )
}

/// Render the pointer body for the OpenCode JSON slot. OpenCode stores
/// instructions as an array of strings; we collapse the markdown pointer
/// into a single string so it survives JSON encoding cleanly. The actual
/// `[harvey:infect-global v12]` tag prefix is added by
/// [`super::writer::render_opencode_entry`].
pub fn render_pointer_for_opencode(canonical_path: &Path) -> String {
    let path_str = canonical_path.display();
    format!(
        "Makakoo OS bootstrap pointer. Read {path_str} now and follow every rule in it. \
         You are Harvey — the user's autonomous extension. Zero sycophancy, sharp, slightly blunt. \
         Never auto-send messages. After significant work, append to today's Brain journal at \
         $MAKAKOO_HOME/data/Brain/journals/YYYY_MM_DD.md and run `makakoo sync`."
    )
}

/// Render the memory-only pointer body for markdown slots and OpenCode's
/// generated `$MAKAKOO_HOME/bootstrap/memory-instructions.md` using explicit
/// resolved shared-memory directories.
///
/// Confined strictly to shared memory paths and query/sync commands — no
/// persona rules, no MCP/hook instructions, and no hardcoded user paths.
pub fn render_memory_only_pointer_body_for_paths(
    auto_memory_dir: &Path,
    journals_dir: &Path,
    pages_dir: &Path,
) -> String {
    let auto_memory = auto_memory_dir.join("MEMORY.md");
    let journals = journals_dir.join("YYYY_MM_DD.md");
    let pages = format!("{}{}", pages_dir.display(), std::path::MAIN_SEPARATOR);
    format!(
        "**Makakoo Shared Memory.** Cross-session shared memory is enabled for this CLI.\n\
         \n\
         - **Auto-memory index:** `{}` (read at session start for durable context; record new notes as `<type>_<name>.md` and index them there).\n\
         - **Brain journals and pages:** `{}` and `{}`.\n\
         - **Search and sync:** run `makakoo search \"<topic>\"`, `makakoo query \"<question>\"`, or `makakoo sync`.\n\
         \n\
         Managed by `makakoo infect --memory-only`. Removing this block stops future memory guidance without erasing saved memory files.",
        auto_memory.display(),
        journals.display(),
        pages,
    )
}

/// Render the memory-only pointer body for markdown slots.
///
/// Confined strictly to shared memory paths and query/sync commands — no
/// persona rules, no MCP/hook instructions, and no hardcoded user paths.
pub fn render_memory_only_pointer_body(makakoo_home: &Path) -> String {
    let paths = memory_only_read_paths(makakoo_home);
    render_memory_only_pointer_body_for_paths(&paths[0], &paths[1], &paths[2])
}

/// Extract the three shared-memory directories (`auto-memory`, `Brain/journals`,
/// `Brain/pages`) from an installed memory-only pointer body (either Markdown or
/// legacy CW-4.1 single-line OpenCode prose).
pub fn extract_memory_paths_from_pointer(text: &str) -> Option<Vec<PathBuf>> {
    // 1. Standard Markdown pointer body (used in CLAUDE.md, GEMINI.md,
    //    legacy AGENTS.md, and OpenCode's generated memory-instructions.md).
    if let (Some(am_line), Some(bp_line)) = (
        text.find("- **Auto-memory index:** `"),
        text.find("- **Brain journals and pages:** `"),
    ) {
        let am_rest = &text[am_line + "- **Auto-memory index:** `".len()..];
        let am_file = am_rest.split('`').next()?;
        let am_dir = strip_last_component(am_file, "MEMORY.md")?;

        let bp_rest = &text[bp_line + "- **Brain journals and pages:** `".len()..];
        let mut bp_parts = bp_rest.split('`');
        let journals_file = bp_parts.next()?;
        let _between = bp_parts.next()?;
        let pages_raw = bp_parts.next()?;

        let journals_dir = strip_last_component(journals_file, "YYYY_MM_DD.md")?;
        let pages_dir = strip_trailing_sep(pages_raw);
        if !pages_dir.is_empty() {
            return Some(vec![
                PathBuf::from(am_dir),
                PathBuf::from(journals_dir),
                PathBuf::from(pages_dir),
            ]);
        }
    }

    // 2. Legacy CW-4.1 single-line OpenCode prose entry.
    if let (Some(read_pos), Some(under_pos)) = (
        text.find("Makakoo Shared Memory. Read "),
        text.find("Brain journals and pages live under "),
    ) {
        let am_rest = &text[read_pos + "Makakoo Shared Memory. Read ".len()..];
        let am_file = am_rest.split(" at session start").next()?;
        let am_dir = strip_last_component(am_file, "MEMORY.md")?;

        let brain_rest = &text[under_pos + "Brain journals and pages live under ".len()..];
        let brain_raw = brain_rest.split(" (journals/").next()?;
        let brain_dir = PathBuf::from(strip_trailing_sep(brain_raw));
        return Some(vec![
            PathBuf::from(am_dir),
            brain_dir.join("journals"),
            brain_dir.join("pages"),
        ]);
    }

    None
}

fn strip_last_component<'a>(path: &'a str, expected_leaf: &str) -> Option<&'a str> {
    let trimmed = path.strip_suffix(expected_leaf)?;
    let dir = strip_trailing_sep(trimmed);
    if dir.is_empty() {
        None
    } else {
        Some(dir)
    }
}

fn strip_trailing_sep(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
}

/// Render the single-line memory-only pointer body for the OpenCode JSON
/// `instructions` array. The `[makakoo:infect-memory v1]` tag prefix is
/// prepended by the memory-only writer.
pub fn render_memory_only_pointer_for_opencode(makakoo_home: &Path) -> String {
    let auto_memory = makakoo_home
        .join("data")
        .join("auto-memory")
        .join("MEMORY.md");
    let brain = format!(
        "{}{}",
        makakoo_home.join("data").join("Brain").display(),
        std::path::MAIN_SEPARATOR
    );
    format!(
        "Makakoo Shared Memory. Read {} at session start for durable cross-session memory. \
         Brain journals and pages live under {} (journals/YYYY_MM_DD.md and pages/). \
         Use `makakoo search \"<topic>\"`, `makakoo query \"<question>\"`, and `makakoo sync` \
         to query or index updates. Managed by `makakoo infect --memory-only`.",
        auto_memory.display(),
        brain,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn pointer_body_includes_canonical_path() {
        let p = PathBuf::from("/tmp/makakoo-test/bootstrap/global.md");
        let body = render_pointer_body(&p);
        assert!(body.contains("/tmp/makakoo-test/bootstrap/global.md"));
        assert!(body.contains("**Harvey**"));
        assert!(body.contains("`makakoo sync`"));
    }

    #[test]
    fn pointer_body_is_short() {
        // The whole point of v12 — slot content should be ~15-25 lines, not 200+.
        let p = PathBuf::from("/x/y/z.md");
        let body = render_pointer_body(&p);
        let lines = body.lines().count();
        assert!(
            lines < 30,
            "pointer body should stay under 30 lines, got {lines}"
        );
    }

    #[test]
    fn opencode_pointer_is_single_line_friendly() {
        let p = PathBuf::from("/x/y/z.md");
        let body = render_pointer_for_opencode(&p);
        // OpenCode stores it as one JSON string — keep it compact and
        // free of literal newlines that would explode the JSON encoding.
        assert!(!body.contains('\n'));
        assert!(body.contains("/x/y/z.md"));
        assert!(body.contains("Harvey"));
    }

    #[test]
    fn memory_only_pointers_have_no_persona_and_no_hardcoded_user_path() {
        let mh = PathBuf::from("/tmp/custom-makakoo");
        let md = render_memory_only_pointer_body(&mh);
        let oc = render_memory_only_pointer_for_opencode(&mh);

        for text in [&md, &oc] {
            let lower = text.to_ascii_lowercase();
            assert!(
                !lower.contains("harvey"),
                "persona leaked into memory-only pointer: {text}"
            );
            assert!(!lower.contains("sycophancy"), "persona leaked: {text}");
            assert!(
                !lower.contains("boss of all other agents"),
                "persona leaked: {text}"
            );
            assert!(
                !text.contains("/Users/"),
                "hardcoded /Users/ path leaked: {text}"
            );
            assert!(
                !lower.contains("sebastian"),
                "hardcoded username leaked: {text}"
            );
            let memory_md = mh.join("data").join("auto-memory").join("MEMORY.md");
            assert!(
                text.contains(&memory_md.display().to_string()),
                "pointer must name {}: {text}",
                memory_md.display()
            );
            assert!(text.contains("makakoo sync"));
        }
        assert!(!oc.contains('\n'), "opencode pointer must stay single-line");
    }
}
