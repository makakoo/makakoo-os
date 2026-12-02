//! Surgical text-span editors and strict format validators for memory-only
//! infect (Markdown slots, OpenCode JSON slots, and TOML refusal validation).
//!
//! Never re-serializes whole user files (`serde_json::to_string_pretty` is
//! never used on existing JSON). Untouched files round-trip byte-for-byte
//! using only the recorded `entryBytes` and separator bytes.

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

// ───────────────────────────────────────────────────────────────────────────
// Common plan types
// ───────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceInsertPlan {
    pub post_text: String,
    pub entry_bytes: String,
    pub separator_before_bytes: String,
    pub separator_after_bytes: String,
    pub created_instructions_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoPlan {
    /// Target file was created by Makakoo and removing the entry empties it.
    Unlink,
    /// Write exact restored content back to disk.
    Write(String),
    /// Owned entry is already absent from disk.
    AlreadyAbsent,
    /// Owned entry was modified by the user — refuse to touch the file.
    Conflict(String),
}

// ───────────────────────────────────────────────────────────────────────────
// Strict TOML refusal primitive (CW-0.3 §3)
// ───────────────────────────────────────────────────────────────────────────

/// Validate that `raw` is strictly well-formed TOML. Used to enforce CW-0.3 §3
/// malformed-TOML refusal before mutating any TOML target.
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
    let memory_span = validate_marker_pair(
        raw,
        "makakoo:infect-memory",
        &MEM_START_RE,
        &MEM_END_RE,
    )?;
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
    let starts: Vec<(usize, usize)> = start_re.find_iter(raw).map(|m| (m.start(), m.end())).collect();
    let ends: Vec<(usize, usize)> = end_re.find_iter(raw).map(|m| (m.start(), m.end())).collect();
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
    format!("{MEMORY_BLOCK_START}\n{}\n{MEMORY_BLOCK_END}", body.trim_end())
}

/// Plan a surgical append of `entry_bytes` to a Markdown file (empty if newly created).
pub fn plan_markdown_insert(orig: &str, entry_bytes: &str) -> SpliceInsertPlan {
    let sep_before = if orig.is_empty()
        || orig.ends_with("\r\n\r\n")
        || orig.ends_with("\n\n")
    {
        ""
    } else if orig.ends_with("\r\n") {
        "\r\n"
    } else if orig.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let sep_after = "\n";
    let mut post_text =
        String::with_capacity(orig.len() + sep_before.len() + entry_bytes.len() + sep_after.len());
    post_text.push_str(orig);
    post_text.push_str(sep_before);
    post_text.push_str(entry_bytes);
    post_text.push_str(sep_after);

    SpliceInsertPlan {
        post_text,
        entry_bytes: entry_bytes.to_string(),
        separator_before_bytes: sep_before.to_string(),
        separator_after_bytes: sep_after.to_string(),
        created_instructions_key: false,
    }
}

/// Surgically replace an existing owned Markdown block in place without
/// touching surrounding bytes.
pub fn plan_markdown_replace(
    current: &str,
    span: (usize, usize),
    new_entry_bytes: &str,
) -> String {
    let mut out = String::with_capacity(current.len() + new_entry_bytes.len());
    out.push_str(&current[..span.0]);
    out.push_str(new_entry_bytes);
    out.push_str(&current[span.1..]);
    out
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

    // Fast path: file is completely untouched since our write -> byte-exact restore.
    if sha256_hex(current.as_bytes()) == entry.post_write_file_sha256 {
        let before = &current[..start];
        let after = &current[end..];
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

    // User edited elsewhere, owned block itself is untouched.
    let before = &current[..start];
    let after = &current[end..];
    let after_trimmed = after
        .strip_prefix(&entry.separator_after_bytes)
        .unwrap_or(after);

    let before_trimmed = if after_trimmed.is_empty() {
        // Nothing follows our block.
        if entry.separator_before_bytes == "\n" && before.ends_with("\n\n") {
            &before[..before.len() - 1]
        } else if entry.separator_before_bytes == "\r\n" && before.ends_with("\r\n\r\n") {
            &before[..before.len() - 2]
        } else if (entry.separator_before_bytes == "\n\n"
            || entry.separator_before_bytes == "\r\n\r\n")
            && before.ends_with(&entry.separator_before_bytes)
        {
            &before[..before.len() - entry.separator_before_bytes.len()]
        } else {
            before
        }
    } else {
        // Content follows our block: keep a line break between before and after.
        if before.ends_with("\r\n\r\n") {
            &before[..before.len() - 2]
        } else if before.ends_with("\n\n") {
            &before[..before.len() - 1]
        } else {
            before
        }
    };

    let mut out = String::with_capacity(before_trimmed.len() + after_trimmed.len());
    out.push_str(before_trimmed);
    out.push_str(after_trimmed);

    if entry.created_file && out.is_empty() {
        Ok(UndoPlan::Unlink)
    } else {
        Ok(UndoPlan::Write(out))
    }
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
    pub legacy_elem_idx: Option<usize>,
}

/// Render the tagged string value stored inside OpenCode's `instructions` array.
pub fn render_memory_opencode_value(body: &str) -> String {
    format!("{} {}", MEMORY_JSON_TAG_PREFIX, body.trim())
}

/// Strictly parse and span-index an OpenCode JSON config document.
///
/// Refuses:
/// - invalid RFC 8259 JSON (comments, trailing commas, syntax errors)
/// - non-object root
/// - duplicate top-level `"instructions"` keys
/// - non-array `"instructions"` value
/// - duplicated `[makakoo:infect-memory` or `[harvey:infect-global` entries
pub fn inspect_opencode_json(raw: &str) -> Result<OpencodeJsonInspection> {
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
    let mut legacy_elem_idx = None;

    if let Some(m_idx) = instructions_member_idx {
        let member = &root.members[m_idx];
        let slice = &raw[member.value_start..member.value_end];
        if !slice.starts_with('[') {
            bail!("malformed OpenCode JSON: \"instructions\" must be a JSON array");
        }
        let mut arr_scanner = JsonScanner::new_at(raw, member.value_start);
        let arr = arr_scanner.scan_array()?;

        let mut mem_matches = Vec::new();
        let mut legacy_matches = Vec::new();
        for (e_idx, elem) in arr.elements.iter().enumerate() {
            if let Some(s) = elem.decoded_string.as_deref() {
                let prefix = prefix_chars(s, 48);
                if prefix.contains(MEMORY_JSON_TAG_FINGERPRINT) {
                    mem_matches.push(e_idx);
                } else if prefix.contains(JSON_TAG_FINGERPRINT) {
                    legacy_matches.push(e_idx);
                }
            }
        }
        if mem_matches.len() > 1 {
            bail!(
                "malformed OpenCode JSON: duplicated {} entries in \"instructions\"",
                MEMORY_JSON_TAG_FINGERPRINT
            );
        }
        if legacy_matches.len() > 1 {
            bail!(
                "malformed OpenCode JSON: duplicated {} entries in \"instructions\"",
                JSON_TAG_FINGERPRINT
            );
        }
        memory_elem_idx = mem_matches.first().copied();
        legacy_elem_idx = legacy_matches.first().copied();
        instructions_array = Some(arr);
    }

    Ok(OpencodeJsonInspection {
        root,
        instructions_member_idx,
        instructions_array,
        memory_elem_idx,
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
pub fn plan_opencode_insert(
    orig: Option<&str>,
    entry_string: &str,
) -> Result<SpliceInsertPlan> {
    let entry_json = serde_json::to_string(entry_string)
        .map_err(|e| anyhow!("failed to encode OpenCode JSON string: {e}"))?;

    let Some(raw) = orig else {
        let sep_before = "{\n  \"instructions\": [\n    ".to_string();
        let sep_after = "\n  ]\n}\n".to_string();
        let post_text = format!("{sep_before}{entry_json}{sep_after}");
        serde_json::from_str::<Value>(&post_text)
            .map_err(|e| anyhow!("internal JSON splice produced invalid JSON: {e}"))?;
        return Ok(SpliceInsertPlan {
            post_text,
            entry_bytes: entry_json,
            separator_before_bytes: sep_before,
            separator_after_bytes: sep_after,
            created_instructions_key: true,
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

    let mut post_text = String::with_capacity(
        raw.len() + sep_before.len() + entry_json.len() + sep_after.len(),
    );
    post_text.push_str(&raw[..insert_pos]);
    post_text.push_str(&sep_before);
    post_text.push_str(&entry_json);
    post_text.push_str(&sep_after);
    post_text.push_str(&raw[insert_pos..]);

    serde_json::from_str::<Value>(&post_text)
        .map_err(|e| anyhow!("internal JSON splice produced invalid JSON: {e}"))?;

    Ok(SpliceInsertPlan {
        post_text,
        entry_bytes: entry_json,
        separator_before_bytes: sep_before,
        separator_after_bytes: sep_after,
        created_instructions_key,
    })
}

/// Surgically replace an existing owned OpenCode JSON string literal in place.
pub fn plan_opencode_replace(
    current: &str,
    elem_span: (usize, usize),
    new_entry_string: &str,
) -> Result<(String, String)> {
    let entry_json = serde_json::to_string(new_entry_string)
        .map_err(|e| anyhow!("failed to encode OpenCode JSON string: {e}"))?;
    let mut out = String::with_capacity(current.len() + entry_json.len());
    out.push_str(&current[..elem_span.0]);
    out.push_str(&entry_json);
    out.push_str(&current[elem_span.1..]);
    serde_json::from_str::<Value>(&out)
        .map_err(|e| anyhow!("internal JSON replace produced invalid JSON: {e}"))?;
    Ok((out, entry_json))
}

/// Compute the ownership-safe surgical undo plan for an OpenCode JSON file.
pub fn plan_opencode_undo(current: &str, entry: &LedgerEntry) -> Result<UndoPlan> {
    let inspection = inspect_opencode_json(current)?;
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

    // Fast path: completely untouched file -> byte-exact restore or unlink.
    if sha256_hex(current.as_bytes()) == entry.post_write_file_sha256 {
        if entry.created_file {
            return Ok(UndoPlan::Unlink);
        }
        let before = &current[..elem.start];
        let after = &current[elem.end..];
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

        if let Some(expected_pre) = entry.pre_write_file_sha256.as_deref() {
            if sha256_hex(restored.as_bytes()) != expected_pre {
                return Ok(UndoPlan::Conflict(format!(
                    "byte-exact pre-write hash mismatch for {}",
                    entry.block_id
                )));
            }
        }
        serde_json::from_str::<Value>(&restored)
            .map_err(|e| anyhow!("restored OpenCode JSON failed validation: {e}"))?;
        return Ok(UndoPlan::Write(restored));
    }

    // User edited elsewhere; owned entry itself is untouched -> surgical removal.
    let (cut_start, cut_end) = if arr.elements.len() > 1 {
        if elem_idx > 0 {
            (arr.elements[elem_idx - 1].end, elem.end)
        } else {
            (elem.start, arr.elements[1].start)
        }
    } else if entry.created_instructions_key {
        let root = &inspection.root;
        if root.members.len() == 1 {
            if entry.created_file {
                return Ok(UndoPlan::Unlink);
            }
            (root.open_brace + 1, root.close_brace)
        } else if instr_m_idx > 0 {
            (
                root.members[instr_m_idx - 1].value_end,
                root.members[instr_m_idx].value_end,
            )
        } else {
            (
                root.members[0].key_start,
                root.members[1].key_start,
            )
        }
    } else {
        // User already had `"instructions"` before our write -> leave empty `[]`.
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
            entry_sha256: sha256_hex(plan.entry_bytes.as_bytes()),
            separator_before_bytes: plan.separator_before_bytes.clone(),
            separator_after_bytes: plan.separator_after_bytes.clone(),
            edit_kind,
            created_instructions_key: plan.created_instructions_key,
            writer_version: "1".into(),
            written_at: "2026-12-02T00:00:00Z".into(),
            state: LedgerEntryState::Owned,
        }
    }

    #[test]
    fn markdown_round_trips_byte_exact_for_all_trailing_variants() {
        let entry = render_memory_markdown_entry("Memory body line 1.\nLine 2.");
        for orig in [
            "",
            "# Notes",
            "# Notes\n",
            "# Notes\n\n",
            "# Notes\r\n",
            "# Notes\r\n\r\n",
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
        let edited = plan.post_text.replace("Original body.", "User tweaked body.");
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
        // Notice non-standard 4-space indentation, key ordering (z before a),
        // compact formatting, empty instructions, populated instructions, unicode escape.
        let cases = [
            "{}",
            "{\n}\n",
            r#"{"z":1,"a":"hello\u0021"}"#,
            "{\n    \"z\":   1,\n    \"theme\": \"dark\"\n}\n",
            "{\n  \"theme\": \"dark\",\n  \"instructions\": []\n}\n",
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
    fn opencode_json_undo_preserves_user_edits_elsewhere() {
        let orig = "{\n  \"theme\": \"dark\"\n}\n";
        let entry_str = render_memory_opencode_value("Memory pointer.");
        let plan = plan_opencode_insert(Some(orig), &entry_str).unwrap();
        let ledger = fake_ledger(Some(orig), &plan, EditKind::OpencodeJson);

        // User changes theme AND adds a new key after instructions.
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

        // User appends their own instruction into the array Makakoo created.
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
        assert!(
            inspect_opencode_json(r#"{"instructions": [], "instructions": []}"#).is_err()
        );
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
}
