//! Surgical text-span editors and strict format validators for memory-only
//! infect (Markdown slots, OpenCode JSON slots, and TOML refusal validation).
//!
//! Never re-serializes whole user files (`serde_json::to_string_pretty` is
//! never used on existing JSON). Untouched files round-trip byte-for-byte and
//! edited-elsewhere files strip ONLY the exact recorded separator + entry bytes
//! without disturbing surrounding user whitespace or newlines. Relocated blocks
//! are detected and reported as conflicts.

use anyhow::{anyhow, bail, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

use super::safe_fs::sha256_hex;
use super::state::LedgerEntry;
use crate::infect::slots::{
    JSON_TAG_FINGERPRINT, MEMORY_BLOCK_END, MEMORY_BLOCK_START, MEMORY_JSON_TAG_FINGERPRINT,
    MEMORY_JSON_TAG_PREFIX,
};

const MAX_ANCHOR_DIGESTS: usize = 64;

// ───────────────────────────────────────────────────────────────────────────
// Common plan types + hashed anchor helpers (zero plaintext user content)
// ───────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorSnapshot {
    pub anchor_before_empty: bool,
    pub entry_start_offset: usize,
    pub prefix_sha256: String,
    pub suffix_sha256: String,
    pub prefix_line_digests: Vec<String>,
    pub opencode_elem_index: Option<usize>,
    pub prefix_key_digests: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceInsertPlan {
    pub post_text: String,
    pub entry_bytes: String,
    pub entry_sha256: String,
    pub separator_before_bytes: String,
    pub separator_after_bytes: String,
    pub created_instructions_key: bool,
    pub anchors: AnchorSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoPlan {
    /// Target file was created by Makakoo and removing the entry empties it.
    Unlink,
    /// Write exact restored content back to disk.
    Write(String),
    /// Owned entry is already absent from disk.
    AlreadyAbsent,
    /// Owned entry was modified or relocated by the user — refuse to touch the file.
    Conflict(String),
}

fn short_digest(text: &str) -> String {
    sha256_hex(text.as_bytes())[..16].to_string()
}

fn collect_line_digests(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let d = short_digest(trimmed);
        if !out.contains(&d) {
            out.push(d);
            if out.len() >= MAX_ANCHOR_DIGESTS {
                break;
            }
        }
    }
    out
}

/// Compute hashed anchor metadata for a Markdown entry at `span` inside `post_text`.
pub fn compute_markdown_anchors(post_text: &str, span: (usize, usize)) -> AnchorSnapshot {
    let before = &post_text[..span.0];
    let after = &post_text[span.1..];
    AnchorSnapshot {
        anchor_before_empty: before.trim().is_empty(),
        entry_start_offset: span.0,
        prefix_sha256: sha256_hex(before.as_bytes()),
        suffix_sha256: sha256_hex(after.as_bytes()),
        prefix_line_digests: collect_line_digests(before),
        opencode_elem_index: None,
        prefix_key_digests: Vec::new(),
    }
}

/// Decode the JSON-encoded OpenCode `instructions` string stored in
/// `LedgerEntry::entry_bytes`.
pub fn decode_opencode_entry_string(entry_bytes: &str) -> Option<String> {
    serde_json::from_str::<String>(entry_bytes).ok()
}

/// Compute hashed anchor metadata for an OpenCode JSON entry inside `post_text`.
pub fn compute_opencode_anchors(post_text: &str) -> Result<AnchorSnapshot> {
    compute_opencode_anchors_for(post_text, &[])
}

/// Compute hashed anchor metadata for an OpenCode JSON entry identified by
/// exact path equality (`exact_targets`) or legacy CW-4.1 tag.
pub fn compute_opencode_anchors_for(
    post_text: &str,
    exact_targets: &[&str],
) -> Result<AnchorSnapshot> {
    let insp = inspect_opencode_json_with_targets(post_text, exact_targets)?;
    let (Some(instr_m_idx), Some(arr), Some(elem_idx)) = (
        insp.instructions_member_idx,
        insp.instructions_array.as_ref(),
        insp.memory_elem_idx,
    ) else {
        bail!("internal error: OpenCode anchor snapshot missing memory entry");
    };
    let elem = &arr.elements[elem_idx];
    let before = &post_text[..elem.start];
    let after = &post_text[elem.end..];

    let mut prefix_elem_digests = Vec::new();
    for prev in &arr.elements[..elem_idx] {
        let d = short_digest(&post_text[prev.start..prev.end]);
        if !prefix_elem_digests.contains(&d) {
            prefix_elem_digests.push(d);
            if prefix_elem_digests.len() >= MAX_ANCHOR_DIGESTS {
                break;
            }
        }
    }

    let mut prefix_key_digests = Vec::new();
    for m in &insp.root.members[..instr_m_idx] {
        let d = short_digest(&m.key_decoded);
        if !prefix_key_digests.contains(&d) {
            prefix_key_digests.push(d);
            if prefix_key_digests.len() >= MAX_ANCHOR_DIGESTS {
                break;
            }
        }
    }

    Ok(AnchorSnapshot {
        anchor_before_empty: elem_idx == 0 && instr_m_idx == 0,
        entry_start_offset: elem.start,
        prefix_sha256: sha256_hex(before.as_bytes()),
        suffix_sha256: sha256_hex(after.as_bytes()),
        prefix_line_digests: prefix_elem_digests,
        opencode_elem_index: Some(elem_idx),
        prefix_key_digests,
    })
}

// ───────────────────────────────────────────────────────────────────────────
// Strict TOML refusal primitive (CW-0.3 §3)
// ───────────────────────────────────────────────────────────────────────────

/// Validate that `raw` is strictly well-formed TOML.
pub fn validate_toml_document(raw: &str) -> Result<()> {
    raw.parse::<toml_edit::DocumentMut>()
        .map_err(|e| anyhow!("malformed TOML: {e}"))?;
    toml::from_str::<toml::Value>(raw).map_err(|e| anyhow!("malformed TOML: {e}"))?;
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// Markdown marker validation + surgical editor
// ───────────────────────────────────────────────────────────────────────────

static MEM_START_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"<!--\s*makakoo:infect-memory\s+START\s+v[^\s>]+\s*-->")
        .expect("memory start regex is valid")
});
static MEM_END_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"<!--\s*makakoo:infect-memory\s+END\s*-->").expect("memory end regex is valid")
});
static LEGACY_START_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"<!--\s*harvey:infect-global\s+START\s+v[^\s>]+\s*-->")
        .expect("legacy start regex is valid")
});
static LEGACY_END_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"<!--\s*harvey:infect-global\s+END\s*-->").expect("legacy end regex is valid")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkdownInspection {
    /// Byte span `(start, end)` of `<!-- makakoo:infect-memory START ... END -->`.
    pub memory_span: Option<(usize, usize)>,
    /// Byte span `(start, end)` of a legacy `<!-- harvey:infect-global START ... END -->`.
    pub legacy_span: Option<(usize, usize)>,
}

/// Strictly validate Markdown markers in `raw`. Refuses unpaired, duplicated,
/// reversed, or unclosed markers for both `makakoo:infect-memory` and
/// `harvey:infect-global`.
pub fn inspect_markdown(raw: &str) -> Result<MarkdownInspection> {
    let memory_span =
        validate_marker_pair(raw, "makakoo:infect-memory", &MEM_START_RE, &MEM_END_RE)?;
    let legacy_span = validate_marker_pair(
        raw,
        "harvey:infect-global",
        &LEGACY_START_RE,
        &LEGACY_END_RE,
    )?;
    Ok(MarkdownInspection {
        memory_span,
        legacy_span,
    })
}

fn validate_marker_pair(
    raw: &str,
    tag: &str,
    start_re: &Regex,
    end_re: &Regex,
) -> Result<Option<(usize, usize)>> {
    let starts: Vec<(usize, usize)> = start_re
        .find_iter(raw)
        .map(|m| (m.start(), m.end()))
        .collect();
    let ends: Vec<(usize, usize)> = end_re
        .find_iter(raw)
        .map(|m| (m.start(), m.end()))
        .collect();
    let total_mentions = raw.matches(tag).count();

    if total_mentions != starts.len() + ends.len() {
        bail!("malformed {tag} markdown marker (unclosed or invalid marker syntax)");
    }
    if starts.len() != ends.len() {
        bail!(
            "unpaired {tag} markdown markers ({} START vs {} END)",
            starts.len(),
            ends.len()
        );
    }
    if starts.len() > 1 {
        bail!(
            "duplicated {tag} markdown markers (found {} blocks)",
            starts.len()
        );
    }
    if let (Some(&(s_start, s_end)), Some(&(e_start, e_end))) = (starts.first(), ends.first()) {
        if e_start < s_end {
            bail!("malformed {tag} markdown markers (END precedes START)");
        }
        return Ok(Some((s_start, e_end)));
    }
    Ok(None)
}

/// Render the exact owned Markdown block bytes (excluding trailing newline
/// separator so undo can reverse separators cleanly).
pub fn render_memory_markdown_entry(body: &str) -> String {
    format!(
        "{MEMORY_BLOCK_START}\n{}\n{MEMORY_BLOCK_END}",
        body.trim_end()
    )
}

/// Plan a surgical append of `entry_bytes` to a Markdown file (empty if newly created).
pub fn plan_markdown_insert(orig: &str, entry_bytes: &str) -> SpliceInsertPlan {
    let sep_before = if orig.is_empty() || orig.ends_with("\r\n\r\n") || orig.ends_with("\n\n") {
        ""
    } else if orig.ends_with("\r\n") {
        "\r\n"
    } else if orig.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let sep_after = "\n";
    splice_markdown(orig, orig.len(), sep_before, entry_bytes, sep_after)
}

fn splice_markdown(
    orig: &str,
    at: usize,
    sep_before: &str,
    entry_bytes: &str,
    sep_after: &str,
) -> SpliceInsertPlan {
    let entry_start = at + sep_before.len();
    let entry_end = entry_start + entry_bytes.len();

    let mut post_text =
        String::with_capacity(orig.len() + sep_before.len() + entry_bytes.len() + sep_after.len());
    post_text.push_str(&orig[..at]);
    post_text.push_str(sep_before);
    post_text.push_str(entry_bytes);
    post_text.push_str(sep_after);
    post_text.push_str(&orig[at..]);

    let anchors = compute_markdown_anchors(&post_text, (entry_start, entry_end));
    let entry_sha256 = sha256_hex(entry_bytes.as_bytes());

    SpliceInsertPlan {
        post_text,
        entry_bytes: entry_bytes.to_string(),
        entry_sha256,
        separator_before_bytes: sep_before.to_string(),
        separator_after_bytes: sep_after.to_string(),
        created_instructions_key: false,
        anchors,
    }
}

// Kimi stores Markdown inside a YAML string. Parse for validation, but never
// reserialize user YAML: the ledger can own only our insertion, not their data.
fn kimi_doc(raw: &str) -> Result<serde_yaml_ng::Value> {
    serde_yaml_ng::from_str(raw).map_err(|e| anyhow!("invalid kimi YAML: {e}"))
}

const KIMI_LAYOUT: &str = "cannot safely edit Kimi ROLE_ADDITIONAL in this YAML layout";

pub fn inspect_kimi(raw: &str) -> Result<MarkdownInspection> {
    let doc = kimi_doc(raw)?;
    let inspection = inspect_markdown(raw)?;
    let role = crate::infect::writer::kimi_role_additional(&doc);
    if inspection.memory_span.is_some() != inspect_markdown(&role)?.memory_span.is_some() {
        bail!(KIMI_LAYOUT);
    }
    Ok(inspection)
}

pub fn indent_kimi_entry(raw: &str, start: usize, entry: &str) -> String {
    entry.replace('\n', &format!("\n{}", line_indent_at(raw, start)))
}

/// Insert a literal block under the deepest existing mapping. When a role
/// already exists, prepend inside its scalar, keeping every original byte.
/// Confirm the decoded role before authorizing a write.
pub fn plan_kimi_insert(raw: &str, entry: &str) -> Result<SpliceInsertPlan> {
    let doc = kimi_doc(raw)?;
    let old_role = crate::infect::writer::kimi_role_additional(&doc);
    let agent = doc.get("agent");
    let args = agent.and_then(|v| v.get("system_prompt_args"));
    let role = args.and_then(|v| v.get("ROLE_ADDITIONAL"));
    let mut at = raw.len();
    let mut before = String::new();
    let mut after = "\n".to_string();
    let indent;
    if agent.is_none() {
        if !raw.is_empty() && !raw.ends_with('\n') {
            before.push('\n');
        }
        if doc.get("version").is_none() {
            before.push_str("version: 1\n");
        }
        before.push_str("agent:\n  name: makakoo\n  extend: default\n  system_prompt_args:\n    ROLE_ADDITIONAL: |-\n");
        indent = "      ".to_string();
    } else {
        let key = if role.is_some() {
            "ROLE_ADDITIONAL:"
        } else if args.is_some() {
            "system_prompt_args:"
        } else {
            "agent:"
        };
        let mut lines = raw.split_inclusive('\n');
        at = 0;
        let line = lines
            .find(|l| {
                at += l.len();
                l.trim_start().starts_with(key)
            })
            .ok_or_else(|| anyhow!(KIMI_LAYOUT))?;
        let value = line.trim_start()[key.len()..].trim_start();
        let spaces = line.len() - line.trim_start().len();
        let child_indent = lines
            .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
            .map(|l| l.len() - l.trim_start().len())
            .filter(|n| *n > spaces)
            .unwrap_or(spaces + 2);
        let child = " ".repeat(child_indent);
        if role.is_some() {
            if !role.is_some_and(|v| v.is_string()) {
                bail!(KIMI_LAYOUT);
            }
            if value.starts_with('|') {
                indent = child;
                if !line.ends_with('\n') {
                    before.push('\n');
                }
                after.push('\n');
            } else {
                // A plain scalar can be promoted to a literal without copying
                // any user bytes into the ledger.
                at -= value.len();
                indent = " ".repeat(spaces + 2);
                before.push_str("|-\n");
                after = format!("\n\n{indent}");
            }
        } else {
            if !line.ends_with('\n') {
                before.push('\n');
            }
            if args.is_none() {
                before.push_str(&format!("{child}system_prompt_args:\n"));
            }
            let key_indent = if args.is_some() {
                child
            } else {
                format!("{child}  ")
            };
            before.push_str(&format!("{key_indent}ROLE_ADDITIONAL: |-\n"));
            indent = format!("{key_indent}  ");
        }
    }
    before.push_str(&indent);
    let indented = entry.replace('\n', &format!("\n{indent}"));
    let plan = splice_markdown(raw, at, &before, &indented, &after);
    let parsed = kimi_doc(&plan.post_text)?;
    let new_role = crate::infect::writer::kimi_role_additional(&parsed);
    if new_role.trim_end() != format!("{entry}\n\n{old_role}").trim_end() {
        bail!(KIMI_LAYOUT);
    }
    Ok(plan)
}

/// Surgically replace an existing owned Markdown block in place without
/// touching surrounding bytes. Returns `(post_text, anchors)`.
pub fn plan_markdown_replace(
    current: &str,
    span: (usize, usize),
    new_entry_bytes: &str,
) -> (String, AnchorSnapshot) {
    let mut out = String::with_capacity(current.len() + new_entry_bytes.len());
    out.push_str(&current[..span.0]);
    out.push_str(new_entry_bytes);
    out.push_str(&current[span.1..]);
    let new_span = (span.0, span.0 + new_entry_bytes.len());
    let anchors = compute_markdown_anchors(&out, new_span);
    (out, anchors)
}

/// Detect whether an unchanged owned Markdown block has been relocated relative
/// to the position and surrounding user content recorded in `entry`.
pub fn detect_markdown_relocation(
    current: &str,
    span: (usize, usize),
    entry: &LedgerEntry,
) -> Option<String> {
    if sha256_hex(current.as_bytes()) == entry.post_write_file_sha256 {
        return None;
    }

    let before = &current[..span.0];
    let after = &current[span.1..];

    let prefix_unchanged = sha256_hex(before.as_bytes()) == entry.prefix_sha256;
    let suffix_unchanged = sha256_hex(after.as_bytes()) == entry.suffix_sha256;

    // Boundary separator integrity: moving the block inline or dropping its
    // surrounding separator bytes is a conflict.
    if !before.ends_with(&entry.separator_before_bytes)
        || !after.starts_with(&entry.separator_after_bytes)
    {
        return Some(format!(
            "owned block {} was relocated or its boundary separator was modified",
            entry.block_id
        ));
    }

    if prefix_unchanged || suffix_unchanged {
        return None;
    }

    // Both sides changed: detect relocation!
    // 1. Block originally followed user content, but now sits at the top of the file.
    if !entry.anchor_before_empty && before.trim().is_empty() {
        return Some(format!(
            "owned block {} was relocated to the start of the file",
            entry.block_id
        ));
    }

    // 2. Any non-empty line that originally preceded our block now appears after it.
    if !entry.prefix_line_digests.is_empty() {
        for line in after.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let d = short_digest(trimmed);
            if entry.prefix_line_digests.contains(&d) {
                return Some(format!(
                    "owned block {} was relocated above prior user content",
                    entry.block_id
                ));
            }
        }
    }

    None
}

/// Compute the ownership-safe undo plan for a Markdown slot.
pub fn plan_markdown_undo(current: &str, entry: &LedgerEntry) -> Result<UndoPlan> {
    let inspection = inspect_markdown(current)?;
    let Some((start, end)) = inspection.memory_span else {
        return Ok(UndoPlan::AlreadyAbsent);
    };

    let found_entry = &current[start..end];
    if sha256_hex(found_entry.as_bytes()) != entry.entry_sha256 {
        return Ok(UndoPlan::Conflict(format!(
            "owned block {} was modified by user",
            entry.block_id
        )));
    }

    if let Some(reason) = detect_markdown_relocation(current, (start, end), entry) {
        return Ok(UndoPlan::Conflict(reason));
    }

    let before = &current[..start];
    let after = &current[end..];

    // Fast path: file is completely untouched since our write -> byte-exact restore.
    if sha256_hex(current.as_bytes()) == entry.post_write_file_sha256 {
        if !before.ends_with(&entry.separator_before_bytes)
            || !after.starts_with(&entry.separator_after_bytes)
        {
            return Ok(UndoPlan::Conflict(format!(
                "separator bytes around {} no longer match ledger",
                entry.block_id
            )));
        }
        let restored_before = &before[..before.len() - entry.separator_before_bytes.len()];
        let restored_after = &after[entry.separator_after_bytes.len()..];
        let mut restored = String::with_capacity(restored_before.len() + restored_after.len());
        restored.push_str(restored_before);
        restored.push_str(restored_after);

        if entry.created_file && restored.is_empty() {
            return Ok(UndoPlan::Unlink);
        }
        if let Some(expected_pre) = entry.pre_write_file_sha256.as_deref() {
            if sha256_hex(restored.as_bytes()) != expected_pre {
                return Ok(UndoPlan::Conflict(format!(
                    "byte-exact pre-write hash mismatch for {}",
                    entry.block_id
                )));
            }
        }
        return Ok(UndoPlan::Write(restored));
    }

    // Edited elsewhere, owned block untouched and un-relocated:
    // remove ONLY the exact stored separator_before + entry + separator_after bytes.
    // Never unlink a file the user has edited since infect wrote it.
    let restored_before = &before[..before.len() - entry.separator_before_bytes.len()];
    let restored_after = &after[entry.separator_after_bytes.len()..];
    let mut out = String::with_capacity(restored_before.len() + restored_after.len());
    out.push_str(restored_before);
    out.push_str(restored_after);

    Ok(UndoPlan::Write(out))
}

// ───────────────────────────────────────────────────────────────────────────
// Strict RFC 8259 JSON span scanner + surgical OpenCode JSON editor
// ───────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct JsonMemberSpan {
    pub key_decoded: String,
    pub key_start: usize,
    #[allow(dead_code)]
    pub key_end: usize,
    pub value_start: usize,
    pub value_end: usize,
}

#[derive(Debug, Clone)]
pub struct JsonObjectSpan {
    pub open_brace: usize,
    pub close_brace: usize,
    pub members: Vec<JsonMemberSpan>,
}

#[derive(Debug, Clone)]
pub struct JsonElemSpan {
    pub start: usize,
    pub end: usize,
    pub decoded_string: Option<String>,
}

#[derive(Debug, Clone)]
pub struct JsonArraySpan {
    pub open_bracket: usize,
    pub close_bracket: usize,
    pub elements: Vec<JsonElemSpan>,
}

#[derive(Debug, Clone)]
pub struct OpencodeJsonInspection {
    pub root: JsonObjectSpan,
    pub instructions_member_idx: Option<usize>,
    pub instructions_array: Option<JsonArraySpan>,
    pub memory_elem_idx: Option<usize>,
    /// True when `memory_elem_idx` matched a legacy CW-4.1 `[makakoo:infect-memory`
    /// inline-prose entry rather than an exact file-path entry.
    pub memory_elem_is_legacy_tag: bool,
    pub legacy_elem_idx: Option<usize>,
}

/// Render the tagged string value stored inside OpenCode's `instructions` array
/// (legacy CW-4.1 format, retained for migration/compat tests).
pub fn render_memory_opencode_value(body: &str) -> String {
    format!("{} {}", MEMORY_JSON_TAG_PREFIX, body.trim())
}

/// Strictly parse and span-index an OpenCode JSON config document (matching
/// legacy `[makakoo:infect-memory` and `[harvey:infect-global` tags).
pub fn inspect_opencode_json(raw: &str) -> Result<OpencodeJsonInspection> {
    inspect_opencode_json_with_targets(raw, &[])
}

/// Strictly parse and span-index an OpenCode JSON config document, identifying
/// the owned memory entry by **exact string equality** against `exact_targets`
/// (typically the absolute path to `$MAKAKOO_HOME/bootstrap/memory-instructions.md`)
/// or by legacy CW-4.1 `[makakoo:infect-memory` tag.
pub fn inspect_opencode_json_with_targets(
    raw: &str,
    exact_targets: &[&str],
) -> Result<OpencodeJsonInspection> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| anyhow!("malformed OpenCode JSON: {e}"))?;
    if !val.is_object() {
        bail!("malformed OpenCode JSON: root value must be a JSON object");
    }

    let mut scanner = JsonScanner::new(raw);
    scanner.skip_ws();
    let root = scanner.scan_root_object()?;
    scanner.skip_ws();
    if scanner.pos != raw.len() {
        bail!("malformed OpenCode JSON: trailing bytes after root object");
    }

    let mut instr_indices = Vec::new();
    for (idx, m) in root.members.iter().enumerate() {
        if m.key_decoded == "instructions" {
            instr_indices.push(idx);
        }
    }
    if instr_indices.len() > 1 {
        bail!("malformed OpenCode JSON: duplicate top-level \"instructions\" key");
    }

    let instructions_member_idx = instr_indices.first().copied();
    let mut instructions_array = None;
    let mut memory_elem_idx = None;
    let mut memory_elem_is_legacy_tag = false;
    let mut legacy_elem_idx = None;

    if let Some(m_idx) = instructions_member_idx {
        let member = &root.members[m_idx];
        let slice = &raw[member.value_start..member.value_end];
        if !slice.starts_with('[') {
            bail!("malformed OpenCode JSON: \"instructions\" must be a JSON array");
        }
        let mut arr_scanner = JsonScanner::new_at(raw, member.value_start);
        let arr = arr_scanner.scan_array()?;

        let mut mem_matches: Vec<(usize, bool)> = Vec::new();
        let mut legacy_matches = Vec::new();
        for (e_idx, elem) in arr.elements.iter().enumerate() {
            if let Some(s) = elem.decoded_string.as_deref() {
                let prefix = prefix_chars(s, 48);
                let is_legacy_mem_tag = prefix.contains(MEMORY_JSON_TAG_FINGERPRINT);
                let is_exact_target = exact_targets.iter().any(|t| !t.is_empty() && *t == s);
                if is_exact_target || is_legacy_mem_tag {
                    mem_matches.push((e_idx, is_legacy_mem_tag));
                } else if prefix.contains(JSON_TAG_FINGERPRINT) {
                    legacy_matches.push(e_idx);
                }
            }
        }
        if mem_matches.len() > 1 {
            bail!("malformed OpenCode JSON: duplicated memory-only entries in \"instructions\"");
        }
        if legacy_matches.len() > 1 {
            bail!(
                "malformed OpenCode JSON: duplicated {} entries in \"instructions\"",
                JSON_TAG_FINGERPRINT
            );
        }
        if let Some(&(idx, is_legacy)) = mem_matches.first() {
            memory_elem_idx = Some(idx);
            memory_elem_is_legacy_tag = is_legacy;
        }
        legacy_elem_idx = legacy_matches.first().copied();
        instructions_array = Some(arr);
    }

    Ok(OpencodeJsonInspection {
        root,
        instructions_member_idx,
        instructions_array,
        memory_elem_idx,
        memory_elem_is_legacy_tag,
        legacy_elem_idx,
    })
}

fn prefix_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Plan a surgical text-span insertion of `entry_string` into an OpenCode JSON
/// file without re-serializing any existing user bytes.
pub fn plan_opencode_insert(orig: Option<&str>, entry_string: &str) -> Result<SpliceInsertPlan> {
    let entry_json = serde_json::to_string(entry_string)
        .map_err(|e| anyhow!("failed to encode OpenCode JSON string: {e}"))?;
    let entry_sha256 = sha256_hex(entry_json.as_bytes());

    let Some(raw) = orig else {
        let sep_before = "{\n  \"instructions\": [\n    ".to_string();
        let sep_after = "\n  ]\n}\n".to_string();
        let post_text = format!("{sep_before}{entry_json}{sep_after}");
        serde_json::from_str::<Value>(&post_text)
            .map_err(|e| anyhow!("internal JSON splice produced invalid JSON: {e}"))?;
        let anchors = compute_opencode_anchors_for(&post_text, &[entry_string])?;
        return Ok(SpliceInsertPlan {
            post_text,
            entry_bytes: entry_json,
            entry_sha256,
            separator_before_bytes: sep_before,
            separator_after_bytes: sep_after,
            created_instructions_key: true,
            anchors,
        });
    };

    let inspection = inspect_opencode_json(raw)?;
    let root = &inspection.root;
    let is_pretty = raw[root.open_brace..root.close_brace].contains('\n');

    let (insert_pos, sep_before, sep_after, created_instructions_key) =
        if let Some(arr) = &inspection.instructions_array {
            let member = &root.members[inspection.instructions_member_idx.unwrap()];
            if arr.elements.is_empty() {
                let inner = &raw[arr.open_bracket + 1..arr.close_bracket];
                let pos = arr.open_bracket + 1;
                if is_pretty {
                    let key_indent = line_indent_at(raw, member.key_start);
                    let unit = detect_indent_unit(raw, root);
                    if inner.contains('\n') {
                        (pos, format!("\n{key_indent}{unit}"), String::new(), false)
                    } else {
                        (
                            pos,
                            format!("\n{key_indent}{unit}"),
                            format!("\n{key_indent}"),
                            false,
                        )
                    }
                } else {
                    (pos, String::new(), String::new(), false)
                }
            } else {
                let last = arr.elements.last().unwrap();
                let pos = last.end;
                let arr_multiline = raw[arr.open_bracket..arr.close_bracket].contains('\n');
                if arr_multiline {
                    let elem_indent = line_indent_at(raw, last.start);
                    (pos, format!(",\n{elem_indent}"), String::new(), false)
                } else {
                    let sep = if raw[arr.open_bracket..arr.close_bracket].contains(", ")
                        || raw.contains(": ")
                    {
                        ", "
                    } else {
                        ","
                    };
                    (pos, sep.to_string(), String::new(), false)
                }
            }
        } else if root.members.is_empty() {
            let inner = &raw[root.open_brace + 1..root.close_brace];
            let pos = root.open_brace + 1;
            if inner.contains('\n') {
                (
                    pos,
                    "\n  \"instructions\": [\n    ".to_string(),
                    "\n  ]".to_string(),
                    true,
                )
            } else if inner.is_empty() {
                (
                    pos,
                    "\n  \"instructions\": [\n    ".to_string(),
                    "\n  ]\n".to_string(),
                    true,
                )
            } else {
                (pos, "\"instructions\":[".to_string(), "]".to_string(), true)
            }
        } else {
            let last = root.members.last().unwrap();
            let pos = last.value_end;
            if is_pretty {
                let key_indent = line_indent_at(raw, last.key_start);
                let unit = detect_indent_unit(raw, root);
                (
                    pos,
                    format!(",\n{key_indent}\"instructions\": [\n{key_indent}{unit}"),
                    format!("\n{key_indent}]"),
                    true,
                )
            } else {
                (
                    pos,
                    ",\"instructions\":[".to_string(),
                    "]".to_string(),
                    true,
                )
            }
        };

    let mut post_text =
        String::with_capacity(raw.len() + sep_before.len() + entry_json.len() + sep_after.len());
    post_text.push_str(&raw[..insert_pos]);
    post_text.push_str(&sep_before);
    post_text.push_str(&entry_json);
    post_text.push_str(&sep_after);
    post_text.push_str(&raw[insert_pos..]);

    serde_json::from_str::<Value>(&post_text)
        .map_err(|e| anyhow!("internal JSON splice produced invalid JSON: {e}"))?;
    let anchors = compute_opencode_anchors_for(&post_text, &[entry_string])?;

    Ok(SpliceInsertPlan {
        post_text,
        entry_bytes: entry_json,
        entry_sha256,
        separator_before_bytes: sep_before,
        separator_after_bytes: sep_after,
        created_instructions_key,
        anchors,
    })
}

/// Surgically replace an existing owned OpenCode JSON string literal in place.
/// Returns `(post_text, entry_json, entry_sha256, anchors)` where `entry_sha256`
/// is always hashed directly over the exact `entry_json` written.
pub fn plan_opencode_replace(
    current: &str,
    elem_span: (usize, usize),
    new_entry_string: &str,
) -> Result<(String, String, String, AnchorSnapshot)> {
    let entry_json = serde_json::to_string(new_entry_string)
        .map_err(|e| anyhow!("failed to encode OpenCode JSON string: {e}"))?;
    let entry_sha256 = sha256_hex(entry_json.as_bytes());
    let mut out = String::with_capacity(current.len() + entry_json.len());
    out.push_str(&current[..elem_span.0]);
    out.push_str(&entry_json);
    out.push_str(&current[elem_span.1..]);
    serde_json::from_str::<Value>(&out)
        .map_err(|e| anyhow!("internal JSON replace produced invalid JSON: {e}"))?;
    let anchors = compute_opencode_anchors_for(&out, &[new_entry_string])?;
    Ok((out, entry_json, entry_sha256, anchors))
}

/// Detect whether an owned OpenCode entry that is no longer matched by exact
/// string equality was modified in place by the user (as opposed to cleanly
/// removed).
pub fn detect_opencode_in_place_tamper(
    current: &str,
    inspection: &OpencodeJsonInspection,
    entry: &LedgerEntry,
) -> Option<String> {
    if inspection.memory_elem_idx.is_some() {
        return None;
    }
    if let Some(arr) = inspection.instructions_array.as_ref() {
        if let Some(idx) = entry.opencode_elem_index {
            if let Some(el) = arr.elements.get(idx) {
                if sha256_hex(&current.as_bytes()[..el.start]) == entry.prefix_sha256
                    && sha256_hex(&current.as_bytes()[el.end..]) == entry.suffix_sha256
                {
                    return Some(format!(
                        "owned OpenCode entry {} was modified by user",
                        entry.block_id
                    ));
                }
            }
        }
        // Also catch edits to our `memory-instructions.md` entry even when
        // the user also modified another key in the same file.
        let owned_str = decode_opencode_entry_string(&entry.entry_bytes);
        if owned_str
            .as_deref()
            .is_some_and(|s| s.contains("memory-instructions.md"))
        {
            for el in &arr.elements {
                if let Some(s) = el.decoded_string.as_deref() {
                    if s.contains("memory-instructions.md") && owned_str.as_deref() != Some(s) {
                        return Some(format!(
                            "owned OpenCode entry {} was modified by user",
                            entry.block_id
                        ));
                    }
                }
            }
        }
    }
    None
}

/// Detect whether an unchanged owned OpenCode entry was relocated inside
/// `"instructions"`, whether `"instructions"` itself was moved ahead of prior
/// keys, or whether the entry bytes were moved to another key.
pub fn detect_opencode_relocation(
    current: &str,
    inspection: &OpencodeJsonInspection,
    entry: &LedgerEntry,
) -> Option<String> {
    if sha256_hex(current.as_bytes()) == entry.post_write_file_sha256 {
        return None;
    }

    let (Some(instr_m_idx), Some(arr), Some(elem_idx)) = (
        inspection.instructions_member_idx,
        inspection.instructions_array.as_ref(),
        inspection.memory_elem_idx,
    ) else {
        if !entry.entry_bytes.is_empty() && current.contains(&entry.entry_bytes) {
            return Some(format!(
                "owned OpenCode entry {} was relocated outside \"instructions\"",
                entry.block_id
            ));
        }
        return None;
    };

    // 1. Check if any sibling element that preceded our entry now follows it.
    if !entry.prefix_line_digests.is_empty() {
        for later in &arr.elements[elem_idx + 1..] {
            let d = short_digest(&current[later.start..later.end]);
            if entry.prefix_line_digests.contains(&d) {
                return Some(format!(
                    "owned OpenCode entry {} was relocated inside \"instructions\"",
                    entry.block_id
                ));
            }
        }
    }

    // 2. Check if any top-level key that preceded `"instructions"` now follows it.
    if !entry.prefix_key_digests.is_empty() {
        for later_member in &inspection.root.members[instr_m_idx + 1..] {
            let d = short_digest(&later_member.key_decoded);
            if entry.prefix_key_digests.contains(&d) {
                return Some(format!(
                    "owned OpenCode \"instructions\" block {} was relocated",
                    entry.block_id
                ));
            }
        }
    }

    None
}

/// Compute the ownership-safe surgical undo plan for an OpenCode JSON file.
pub fn plan_opencode_undo(current: &str, entry: &LedgerEntry) -> Result<UndoPlan> {
    let owned_str = decode_opencode_entry_string(&entry.entry_bytes);
    let owned_targets: Vec<&str> = owned_str.iter().map(String::as_str).collect();
    let inspection = inspect_opencode_json_with_targets(current, &owned_targets)?;
    if let Some(reason) = detect_opencode_relocation(current, &inspection, entry) {
        return Ok(UndoPlan::Conflict(reason));
    }
    if let Some(reason) = detect_opencode_in_place_tamper(current, &inspection, entry) {
        return Ok(UndoPlan::Conflict(reason));
    }

    let (Some(instr_m_idx), Some(arr), Some(elem_idx)) = (
        inspection.instructions_member_idx,
        inspection.instructions_array.as_ref(),
        inspection.memory_elem_idx,
    ) else {
        return Ok(UndoPlan::AlreadyAbsent);
    };

    let elem = &arr.elements[elem_idx];
    let found_entry = &current[elem.start..elem.end];
    if sha256_hex(found_entry.as_bytes()) != entry.entry_sha256 {
        return Ok(UndoPlan::Conflict(format!(
            "owned OpenCode entry {} was modified by user",
            entry.block_id
        )));
    }

    let before = &current[..elem.start];
    let after = &current[elem.end..];

    // Fast path: completely untouched file -> byte-exact restore or unlink.
    // Triage #1 (Codex P1-1): NEVER unlink a file the user has edited or that
    // contains any user key or other instruction entry. Unlink ONLY if the file
    // was created by infect, is untouched since infect wrote it, AND holds
    // nothing whatsoever beyond what infect created.
    let file_untouched = sha256_hex(current.as_bytes()) == entry.post_write_file_sha256;
    if file_untouched {
        if entry.created_file {
            let holds_only_owned = entry.created_instructions_key
                && inspection.root.members.len() == 1
                && arr.elements.len() == 1
                && before == entry.separator_before_bytes
                && after == entry.separator_after_bytes;
            if holds_only_owned {
                return Ok(UndoPlan::Unlink);
            }
            // Fall through to surgical removal — never delete user keys/entries.
        } else if let Some(expected_pre) = entry.pre_write_file_sha256.as_deref() {
            if !before.ends_with(&entry.separator_before_bytes)
                || !after.starts_with(&entry.separator_after_bytes)
            {
                return Ok(UndoPlan::Conflict(format!(
                    "separator bytes around {} no longer match ledger",
                    entry.block_id
                )));
            }
            let restored_before = &before[..before.len() - entry.separator_before_bytes.len()];
            let restored_after = &after[entry.separator_after_bytes.len()..];
            let mut restored = String::with_capacity(restored_before.len() + restored_after.len());
            restored.push_str(restored_before);
            restored.push_str(restored_after);

            if sha256_hex(restored.as_bytes()) != expected_pre {
                return Ok(UndoPlan::Conflict(format!(
                    "byte-exact pre-write hash mismatch for {}",
                    entry.block_id
                )));
            }
            serde_json::from_str::<Value>(&restored)
                .map_err(|e| anyhow!("restored OpenCode JSON failed validation: {e}"))?;
            return Ok(UndoPlan::Write(restored));
        }
    }

    // User edited elsewhere (or pointer was updated after user edits); owned
    // entry itself is untouched and un-relocated. NEVER unlink this file.
    // Whenever our exact recorded separator_before/separator_after bytes are
    // still intact around our sole element and removing them produces valid
    // JSON, remove ONLY those exact bytes so original inner whitespace (e.g.
    // `"instructions":[   ]`) is preserved verbatim.
    if arr.elements.len() == 1
        && before.ends_with(&entry.separator_before_bytes)
        && after.starts_with(&entry.separator_after_bytes)
    {
        let cut_start = elem.start - entry.separator_before_bytes.len();
        let cut_end = elem.end + entry.separator_after_bytes.len();
        let mut exact = String::with_capacity(current.len());
        exact.push_str(&current[..cut_start]);
        exact.push_str(&current[cut_end..]);
        if serde_json::from_str::<Value>(&exact).is_ok() {
            return Ok(UndoPlan::Write(exact));
        }
    }

    let (cut_start, cut_end) = if arr.elements.len() > 1 {
        if elem_idx > 0 {
            (arr.elements[elem_idx - 1].end, elem.end)
        } else {
            (elem.start, arr.elements[1].start)
        }
    } else if entry.created_instructions_key {
        let root = &inspection.root;
        if root.members.len() == 1 {
            (root.open_brace + 1, root.close_brace)
        } else if instr_m_idx > 0 {
            (
                root.members[instr_m_idx - 1].value_end,
                root.members[instr_m_idx].value_end,
            )
        } else {
            (root.members[0].key_start, root.members[1].key_start)
        }
    } else {
        (arr.open_bracket + 1, arr.close_bracket)
    };

    let mut out = String::with_capacity(current.len());
    out.push_str(&current[..cut_start]);
    out.push_str(&current[cut_end..]);
    serde_json::from_str::<Value>(&out)
        .map_err(|e| anyhow!("surgical OpenCode JSON undo produced invalid JSON: {e}"))?;
    Ok(UndoPlan::Write(out))
}

fn line_indent_at(raw: &str, byte_pos: usize) -> &str {
    let line_start = raw[..byte_pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let prefix = &raw[line_start..byte_pos];
    let ws_len = prefix
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    &prefix[..ws_len]
}

fn detect_indent_unit(raw: &str, root: &JsonObjectSpan) -> String {
    if let Some(first) = root.members.first() {
        let indent = line_indent_at(raw, first.key_start);
        if !indent.is_empty() {
            return indent.to_string();
        }
    }
    "  ".to_string()
}

// ───────────────────────────────────────────────────────────────────────────
// Minimal RFC 8259 byte-span scanner (pairs with serde_json strict parser)
// ───────────────────────────────────────────────────────────────────────────

struct JsonScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonScanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn new_at(src: &'a str, pos: usize) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<usize> {
        match self.peek() {
            Some(b) if b == expected => {
                let p = self.pos;
                self.pos += 1;
                Ok(p)
            }
            other => bail!(
                "JSON scan expected '{}' at byte {}, got {:?}",
                expected as char,
                self.pos,
                other.map(|b| b as char)
            ),
        }
    }

    fn scan_string_span(&mut self) -> Result<(usize, usize, String)> {
        let start = self.expect_byte(b'"')?;
        while let Some(b) = self.peek() {
            self.pos += 1;
            if b == b'\\' {
                if self.pos >= self.bytes.len() {
                    bail!("unterminated JSON escape");
                }
                self.pos += 1;
            } else if b == b'"' {
                let end = self.pos;
                let decoded: String = serde_json::from_str(&self.src[start..end])
                    .map_err(|e| anyhow!("invalid JSON string token: {e}"))?;
                return Ok((start, end, decoded));
            }
        }
        bail!("unterminated JSON string at byte {start}");
    }

    fn skip_value(&mut self) -> Result<(usize, usize)> {
        self.skip_ws();
        let start = self.pos;
        match self.peek() {
            Some(b'{') => {
                let obj = self.scan_root_object()?;
                Ok((start, obj.close_brace + 1))
            }
            Some(b'[') => {
                let arr = self.scan_array()?;
                Ok((start, arr.close_bracket + 1))
            }
            Some(b'"') => {
                let (s, e, _) = self.scan_string_span()?;
                Ok((s, e))
            }
            Some(b't') => {
                self.consume_literal(b"true")?;
                Ok((start, self.pos))
            }
            Some(b'f') => {
                self.consume_literal(b"false")?;
                Ok((start, self.pos))
            }
            Some(b'n') => {
                self.consume_literal(b"null")?;
                Ok((start, self.pos))
            }
            Some(b'-' | b'0'..=b'9') => {
                while let Some(b) = self.peek() {
                    if matches!(b, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                Ok((start, self.pos))
            }
            other => bail!("unexpected JSON token {:?} at byte {}", other, self.pos),
        }
    }

    fn consume_literal(&mut self, lit: &[u8]) -> Result<()> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            bail!("invalid JSON literal at byte {}", self.pos);
        }
    }

    fn scan_root_object(&mut self) -> Result<JsonObjectSpan> {
        let open_brace = self.expect_byte(b'{')?;
        let mut members = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            let close_brace = self.expect_byte(b'}')?;
            return Ok(JsonObjectSpan {
                open_brace,
                close_brace,
                members,
            });
        }
        loop {
            self.skip_ws();
            let (key_start, key_end, key_decoded) = self.scan_string_span()?;
            self.skip_ws();
            self.expect_byte(b':')?;
            self.skip_ws();
            let (value_start, value_end) = self.skip_value()?;
            members.push(JsonMemberSpan {
                key_decoded,
                key_start,
                key_end,
                value_start,
                value_end,
            });
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    let close_brace = self.expect_byte(b'}')?;
                    return Ok(JsonObjectSpan {
                        open_brace,
                        close_brace,
                        members,
                    });
                }
                other => bail!(
                    "expected ',' or '}}' in JSON object at byte {}, got {:?}",
                    self.pos,
                    other.map(|b| b as char)
                ),
            }
        }
    }

    fn scan_array(&mut self) -> Result<JsonArraySpan> {
        let open_bracket = self.expect_byte(b'[')?;
        let mut elements = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            let close_bracket = self.expect_byte(b']')?;
            return Ok(JsonArraySpan {
                open_bracket,
                close_bracket,
                elements,
            });
        }
        loop {
            self.skip_ws();
            let elem = if self.peek() == Some(b'"') {
                let (start, end, decoded) = self.scan_string_span()?;
                JsonElemSpan {
                    start,
                    end,
                    decoded_string: Some(decoded),
                }
            } else {
                let (start, end) = self.skip_value()?;
                JsonElemSpan {
                    start,
                    end,
                    decoded_string: None,
                }
            };
            elements.push(elem);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    let close_bracket = self.expect_byte(b']')?;
                    return Ok(JsonArraySpan {
                        open_bracket,
                        close_bracket,
                        elements,
                    });
                }
                other => bail!(
                    "expected ',' or ']' in JSON array at byte {}, got {:?}",
                    self.pos,
                    other.map(|b| b as char)
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infect::memory::state::{EditKind, LedgerEntryState};

    fn fake_ledger(
        orig: Option<&str>,
        plan: &SpliceInsertPlan,
        edit_kind: EditKind,
    ) -> LedgerEntry {
        LedgerEntry {
            host: "test".into(),
            resolved_real_path: "/tmp/test".into(),
            block_id: "block:test".into(),
            created_file: orig.is_none(),
            pre_write_file_sha256: orig.map(|s| sha256_hex(s.as_bytes())),
            post_write_file_sha256: sha256_hex(plan.post_text.as_bytes()),
            entry_bytes: plan.entry_bytes.clone(),
            entry_sha256: plan.entry_sha256.clone(),
            separator_before_bytes: plan.separator_before_bytes.clone(),
            separator_after_bytes: plan.separator_after_bytes.clone(),
            edit_kind,
            created_instructions_key: plan.created_instructions_key,
            anchor_before_empty: plan.anchors.anchor_before_empty,
            entry_start_offset: plan.anchors.entry_start_offset,
            prefix_sha256: plan.anchors.prefix_sha256.clone(),
            suffix_sha256: plan.anchors.suffix_sha256.clone(),
            prefix_line_digests: plan.anchors.prefix_line_digests.clone(),
            opencode_elem_index: plan.anchors.opencode_elem_index,
            prefix_key_digests: plan.anchors.prefix_key_digests.clone(),
            writer_version: "1".into(),
            written_at: "2026-12-02T00:00:00Z".into(),
            state: LedgerEntryState::Owned,
        }
    }

    #[test]
    fn kimi_role_splice_round_trips_without_reformatting_user_yaml() {
        let entry = render_memory_markdown_entry("First line.\n\n- A list\n- Another item");
        for raw in [
            "",
            "version: 1\n# user comment\n",
            "version: 1\nagent:\n  name: user\n  model: user-model\n",
            "agent:\n    system_prompt_args:\n        OTHER: 123\n",
            "agent:\n  system_prompt_args:\n    ROLE_ADDITIONAL: existing role",
            "agent:\n  system_prompt_args:\n    ROLE_ADDITIONAL: |-\n      My role\n  model: test\n",
        ] {
            let plan = plan_kimi_insert(raw, &entry).unwrap();
            let (start, end) = inspect_kimi(&plan.post_text).unwrap().memory_span.unwrap();
            assert_eq!(indent_kimi_entry(&plan.post_text, start, &entry), plan.post_text[start..end]);
            let ledger = fake_ledger(Some(raw), &plan, EditKind::MarkdownBlock);
            assert_eq!(plan_markdown_undo(&plan.post_text, &ledger).unwrap(), UndoPlan::Write(raw.into()));
            assert!(!ledger.separator_before_bytes.contains("user-model"));
        }
        let fresh = plan_kimi_insert("", &entry).unwrap();
        let ledger = fake_ledger(None, &fresh, EditKind::MarkdownBlock);
        assert_eq!(
            plan_markdown_undo(&fresh.post_text, &ledger).unwrap(),
            UndoPlan::Unlink
        );
        assert!(plan_kimi_insert("agent: [", &entry).is_err());
    }

    #[test]
    fn markdown_round_trips_byte_exact_for_all_trailing_variants_including_bom() {
        let entry = render_memory_markdown_entry("Memory body line 1.\nLine 2.");
        for orig in [
            "",
            "# Notes",
            "# Notes\n",
            "# Notes\n\n",
            "# Notes\r\n",
            "# Notes\r\n\r\n",
            "\u{feff}# BOM Notes\r\n",
            "# Notes\n  custom   spacing  \n",
        ] {
            let plan = plan_markdown_insert(orig, &entry);
            let ledger = fake_ledger(Some(orig), &plan, EditKind::MarkdownBlock);
            let undo = plan_markdown_undo(&plan.post_text, &ledger).unwrap();
            assert_eq!(
                undo,
                UndoPlan::Write(orig.to_string()),
                "failed byte-exact round-trip for orig={orig:?}"
            );
        }
    }

    #[test]
    fn markdown_edited_undo_preserves_exact_user_newlines_a_nn_append_b() {
        // Codex P1 #7 minimal case: start with "A\n\n", infect, append "B", undo -> "A\n\nB".
        let orig = "A\n\n";
        let entry = render_memory_markdown_entry("Memory body.");
        let plan = plan_markdown_insert(orig, &entry);
        let ledger = fake_ledger(Some(orig), &plan, EditKind::MarkdownBlock);

        let edited = format!("{}B", plan.post_text);
        let undo = plan_markdown_undo(&edited, &ledger).unwrap();
        assert_eq!(undo, UndoPlan::Write("A\n\nB".to_string()));
    }

    #[test]
    fn markdown_relocated_unchanged_block_is_reported_as_conflict() {
        // Codex P1 #7 minimal case: moving an unchanged block must be a relocation conflict.
        let orig = "# Section 1\n\n# Section 2\n";
        let entry = render_memory_markdown_entry("Memory body.");
        let plan = plan_markdown_insert(orig, &entry);
        let ledger = fake_ledger(Some(orig), &plan, EditKind::MarkdownBlock);

        // Relocated to top of file.
        let moved_top = format!("{entry}\n\n# Section 1\n\n# Section 2\n");
        assert!(
            matches!(
                plan_markdown_undo(&moved_top, &ledger).unwrap(),
                UndoPlan::Conflict(_)
            ),
            "moving unchanged block to top must be a relocation conflict"
        );

        // Relocated between Section 1 and Section 2.
        let moved_mid = format!("# Section 1\n\n{entry}\n\n# Section 2\n");
        assert!(
            matches!(
                plan_markdown_undo(&moved_mid, &ledger).unwrap(),
                UndoPlan::Conflict(_)
            ),
            "moving unchanged block between sections must be a relocation conflict"
        );
    }

    #[test]
    fn markdown_undo_unlinks_newly_created_file_and_preserves_user_edits() {
        let entry = render_memory_markdown_entry("Memory body.");
        let plan = plan_markdown_insert("", &entry);
        let ledger = fake_ledger(None, &plan, EditKind::MarkdownBlock);
        assert_eq!(
            plan_markdown_undo(&plan.post_text, &ledger).unwrap(),
            UndoPlan::Unlink
        );

        let with_user_edit = format!("{}# Added by user\n", plan.post_text);
        assert_eq!(
            plan_markdown_undo(&with_user_edit, &ledger).unwrap(),
            UndoPlan::Write("# Added by user\n".to_string())
        );
    }

    #[test]
    fn markdown_undo_detects_user_edit_inside_owned_block_as_conflict() {
        let entry = render_memory_markdown_entry("Original body.");
        let plan = plan_markdown_insert("# Notes\n", &entry);
        let ledger = fake_ledger(Some("# Notes\n"), &plan, EditKind::MarkdownBlock);
        let edited = plan
            .post_text
            .replace("Original body.", "User tweaked body.");
        assert!(matches!(
            plan_markdown_undo(&edited, &ledger).unwrap(),
            UndoPlan::Conflict(_)
        ));
    }

    #[test]
    fn markdown_refuses_malformed_markers() {
        assert!(inspect_markdown("<!-- makakoo:infect-memory START v1 -->\nunclosed").is_err());
        assert!(inspect_markdown("<!-- makakoo:infect-memory END -->\norphan").is_err());
        assert!(inspect_markdown(
            "<!-- makakoo:infect-memory END -->\n<!-- makakoo:infect-memory START v1 -->"
        )
        .is_err());
        assert!(inspect_markdown(
            "<!-- makakoo:infect-memory START v1 -->\na\n<!-- makakoo:infect-memory END -->\n\
             <!-- makakoo:infect-memory START v1 -->\nb\n<!-- makakoo:infect-memory END -->"
        )
        .is_err());
        assert!(inspect_markdown("<!-- makakoo:infect-memory START v1").is_err());
        assert!(inspect_markdown("<!-- harvey:infect-global START v12 -->\nunpaired").is_err());
    }

    #[test]
    fn opencode_json_round_trips_byte_exact_without_reserializing() {
        let entry_str = render_memory_opencode_value("Memory pointer.");
        let cases = [
            "{}",
            "{\n}\n",
            r#"{"z":1,"a":"hello\u0021"}"#,
            "{\n    \"z\":   1,\n    \"theme\": \"dark\"\n}\n",
            "{\n  \"theme\": \"dark\",\n  \"instructions\": []\n}\n",
            "{\n  \"theme\": \"dark\",\n  \"instructions\": [   ]\n}\n",
            "{\"theme\":\"dark\",\"instructions\":[   ]}",
            "{\n  \"theme\": \"dark\",\n  \"instructions\": [\n    \"user-rule.md\"\n  ]\n}\n",
            "{\"instructions\":[\"a.md\", \"b.md\"],\"theme\":\"dark\"}",
        ];
        for orig in cases {
            let plan = plan_opencode_insert(Some(orig), &entry_str).unwrap();
            let ledger = fake_ledger(Some(orig), &plan, EditKind::OpencodeJson);
            let undo = plan_opencode_undo(&plan.post_text, &ledger).unwrap();
            assert_eq!(
                undo,
                UndoPlan::Write(orig.to_string()),
                "OpenCode JSON failed byte-exact round-trip for orig={orig:?}\npost={:?}",
                plan.post_text
            );
        }
    }

    #[test]
    fn opencode_edited_undo_preserves_original_whitespace_inside_instructions() {
        // Codex P1 #7 minimal case: "instructions":[   ], infect, edit unrelated key, undo -> keeps spaces!
        let entry_str = render_memory_opencode_value("Memory pointer.");
        for orig in [
            "{\"theme\":\"dark\",\"instructions\":[   ]}",
            "{\n  \"theme\": \"dark\",\n  \"instructions\": [   ]\n}\n",
        ] {
            let plan = plan_opencode_insert(Some(orig), &entry_str).unwrap();
            let ledger = fake_ledger(Some(orig), &plan, EditKind::OpencodeJson);
            let edited = plan.post_text.replace("\"dark\"", "\"light\"");
            let expected = orig.replace("\"dark\"", "\"light\"");
            let undo = plan_opencode_undo(&edited, &ledger).unwrap();
            assert_eq!(
                undo,
                UndoPlan::Write(expected),
                "OpenCode edited undo must preserve original whitespace inside instructions for {orig:?}"
            );
        }
    }

    #[test]
    fn opencode_relocated_unchanged_entry_is_reported_as_conflict() {
        let orig = "{\"theme\":\"dark\",\"instructions\":[\"a.md\", \"b.md\"]}";
        let entry_str = render_memory_opencode_value("Memory pointer.");
        let plan = plan_opencode_insert(Some(orig), &entry_str).unwrap();
        let ledger = fake_ledger(Some(orig), &plan, EditKind::OpencodeJson);

        // Move unchanged owned entry from index 2 to index 0.
        let moved = format!(
            "{{\"theme\":\"dark\",\"instructions\":[{}, \"a.md\", \"b.md\"]}}",
            plan.entry_bytes
        );
        assert!(
            matches!(
                plan_opencode_undo(&moved, &ledger).unwrap(),
                UndoPlan::Conflict(_)
            ),
            "moving unchanged OpenCode entry inside instructions must be a relocation conflict"
        );

        // Move `"instructions"` member ahead of `"theme"`.
        let moved_key = format!(
            "{{\"instructions\":[\"a.md\", \"b.md\", {}],\"theme\":\"dark\"}}",
            plan.entry_bytes
        );
        assert!(
            matches!(
                plan_opencode_undo(&moved_key, &ledger).unwrap(),
                UndoPlan::Conflict(_)
            ),
            "relocating instructions key ahead of prior keys must be a relocation conflict"
        );
    }

    #[test]
    fn opencode_json_undo_preserves_user_edits_elsewhere() {
        let orig = "{\n  \"theme\": \"dark\"\n}\n";
        let entry_str = render_memory_opencode_value("Memory pointer.");
        let plan = plan_opencode_insert(Some(orig), &entry_str).unwrap();
        let ledger = fake_ledger(Some(orig), &plan, EditKind::OpencodeJson);

        let edited = plan
            .post_text
            .replace("\"dark\"", "\"light\"")
            .replace("\n}\n", ",\n  \"model\": \"gpt-5\"\n}\n");
        let UndoPlan::Write(restored) = plan_opencode_undo(&edited, &ledger).unwrap() else {
            panic!("expected Write");
        };
        let parsed: Value = serde_json::from_str(&restored).unwrap();
        assert_eq!(parsed["theme"], "light");
        assert_eq!(parsed["model"], "gpt-5");
        assert!(parsed.get("instructions").is_none());
    }

    #[test]
    fn opencode_json_undo_preserves_user_added_sibling_instruction() {
        let orig = "{\n  \"theme\": \"dark\"\n}\n";
        let entry_str = render_memory_opencode_value("Memory pointer.");
        let plan = plan_opencode_insert(Some(orig), &entry_str).unwrap();
        let ledger = fake_ledger(Some(orig), &plan, EditKind::OpencodeJson);

        let edited = plan.post_text.replace(
            &plan.entry_bytes,
            &format!("{},\n    \"my-custom.md\"", plan.entry_bytes),
        );
        let UndoPlan::Write(restored) = plan_opencode_undo(&edited, &ledger).unwrap() else {
            panic!("expected Write");
        };
        let parsed: Value = serde_json::from_str(&restored).unwrap();
        assert_eq!(parsed["instructions"], serde_json::json!(["my-custom.md"]));
        assert_eq!(parsed["theme"], "dark");
    }

    #[test]
    fn opencode_json_refuses_malformed_and_detects_edited_entry_conflict() {
        assert!(inspect_opencode_json("{not valid").is_err());
        assert!(inspect_opencode_json("[1, 2, 3]").is_err());
        assert!(inspect_opencode_json(r#"{"instructions": "not-an-array"}"#).is_err());
        assert!(inspect_opencode_json(r#"{"instructions": [], "instructions": []}"#).is_err());
        assert!(inspect_opencode_json(
            r#"{"instructions": ["[makakoo:infect-memory v1] a", "[makakoo:infect-memory v1] b"]}"#
        )
        .is_err());

        let orig = "{\n  \"theme\": \"dark\"\n}\n";
        let entry_str = render_memory_opencode_value("Memory pointer.");
        let plan = plan_opencode_insert(Some(orig), &entry_str).unwrap();
        let ledger = fake_ledger(Some(orig), &plan, EditKind::OpencodeJson);
        let tampered = plan.post_text.replace("Memory pointer.", "User edited.");
        assert!(matches!(
            plan_opencode_undo(&tampered, &ledger).unwrap(),
            UndoPlan::Conflict(_)
        ));
    }

    #[test]
    fn toml_validator_refuses_malformed_toml() {
        assert!(validate_toml_document("[mcp_servers.test]\ncommand = \"ok\"\n").is_ok());
        assert!(validate_toml_document("[mcp_servers.broken\ncommand = \"nope\"").is_err());
        assert!(validate_toml_document("key = \"unterminated").is_err());
        assert!(validate_toml_document("= missing_key").is_err());
    }

    #[test]
    fn opencode_created_file_with_user_key_and_pointer_update_never_unlinks_and_preserves_key_byte_exact(
    ) {
        // Triage #1 (Codex P1-1): create -> user adds a key -> pointer update -> disconnect.
        let path_v1 = "/tmp/mh-a/bootstrap/memory-instructions.md";
        let path_v2 = "/tmp/mh-b/bootstrap/memory-instructions.md";
        let plan = plan_opencode_insert(None, path_v1).unwrap();
        let mut ledger = fake_ledger(None, &plan, EditKind::OpencodeJson);
        assert!(ledger.created_file);

        // User adds a provider key after `"instructions"`.
        let with_provider = format!(
            "{{\n  \"instructions\": [\n    \"{}\"\n  ],\n  \"provider\": {{\n    \"openai\": {{\"apiKey\": \"sk-keep\"}}\n  }}\n}}\n",
            path_v1
        );
        // Simulate pointer update after moving MAKAKOO_HOME (must NOT re-baseline created_file!).
        let insp = inspect_opencode_json_with_targets(&with_provider, &[path_v1]).unwrap();
        let elem =
            &insp.instructions_array.as_ref().unwrap().elements[insp.memory_elem_idx.unwrap()];
        let (post_text, new_entry_json, new_entry_sha, anchors) =
            plan_opencode_replace(&with_provider, (elem.start, elem.end), path_v2).unwrap();
        ledger.created_file = false;
        ledger.pre_write_file_sha256 = None;
        ledger.post_write_file_sha256 = sha256_hex(post_text.as_bytes());
        ledger.entry_bytes = new_entry_json;
        ledger.entry_sha256 = new_entry_sha;
        ledger.anchor_before_empty = anchors.anchor_before_empty;
        ledger.entry_start_offset = anchors.entry_start_offset;
        ledger.prefix_sha256 = anchors.prefix_sha256;
        ledger.suffix_sha256 = anchors.suffix_sha256;
        ledger.prefix_line_digests = anchors.prefix_line_digests;
        ledger.opencode_elem_index = anchors.opencode_elem_index;
        ledger.prefix_key_digests = anchors.prefix_key_digests;

        let undo = plan_opencode_undo(&post_text, &ledger).unwrap();
        assert_eq!(
            undo,
            UndoPlan::Write(
                "{\n  \"provider\": {\n    \"openai\": {\"apiKey\": \"sk-keep\"}\n  }\n}\n"
                    .to_string()
            ),
            "disconnect after pointer update must keep user provider key byte-exact"
        );
    }

    #[test]
    fn opencode_exact_path_entry_round_trips_and_detects_in_place_tamper() {
        let orig = "{\n  \"theme\": \"dark\",\n  \"instructions\": [\n    \"local.md\"\n  ]\n}\n";
        let path_str = "/tmp/mh/bootstrap/memory-instructions.md";
        let plan = plan_opencode_insert(Some(orig), path_str).unwrap();
        let ledger = fake_ledger(Some(orig), &plan, EditKind::OpencodeJson);

        assert_eq!(
            plan_opencode_undo(&plan.post_text, &ledger).unwrap(),
            UndoPlan::Write(orig.to_string())
        );

        let tampered = plan
            .post_text
            .replace("memory-instructions.md", "user-edited.md");
        assert!(matches!(
            plan_opencode_undo(&tampered, &ledger).unwrap(),
            UndoPlan::Conflict(_)
        ));
    }
}
