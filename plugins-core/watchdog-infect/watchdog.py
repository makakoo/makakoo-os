#!/usr/bin/env python3
"""Watchdog that catches + heals `makakoo infect` drift on a SANCHO tick.

Runs read-only audits every 6h:
- For authorized memory-only hosts (present in the HOME-scoped ownership ledger
  and not revoked), verifies via `makakoo infect --memory-only --verify --json`
  (full-block SHA-256 check) and heals drift strictly via the consent-checking
  repair-only command (`makakoo infect --memory-only --repair --host <id>`),
  never via `infect --memory-only --host <id>` and never via `infect --global`.
- Revoked hosts are never healed.
- Global repair never infers consent from `bootstrap/global.md` and never runs
  while a memory-only `pendingOp` is unresolved. It only refreshes non-revoked,
  non-memory-only hosts that still have an existing global-infect block on disk
  that drifted (never adding absent hosts without a global block), always using
  explicit `--target <hosts>`.
- Incomplete, mistyped, unknown-version, symlinked, or unreadable state fails
  closed (exit 2) without invoking `makakoo`.

Exit codes:
  0 — clean, or drift detected and successfully healed
  1 — drift detected but post-heal verify *still* dirty (conflict or unresolved pendingOp)
  2 — `makakoo` binary not on PATH, state invalid, or JSON output unparseable
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import stat
import subprocess
import sys
from datetime import datetime
from pathlib import Path
from typing import Any

MAX_DRIFT_FOR_CRITICAL = 3
FALLBACK_BINARY = Path.home() / ".cargo" / "bin" / "makakoo"
MEMORY_STATE_SCHEMA_VERSION = 1
MEMORY_DRIFT_ISSUES = frozenset({
    "bootstrap-missing",
    "bootstrap-stale",
    "memory-symlink-broken",
    "memory-symlink-wrong-target",
})
MEMORY_ONLY_DRIFT_ISSUES = frozenset({
    "memory-only-missing",
    "memory-only-conflict",
})
_STATE_ROOT_KEYS = frozenset({"schemaVersion", "revocations", "entries", "pendingOps"})
_REVOCATION_KEYS = frozenset({"revokedAt", "reason"})
_LEDGER_ENTRY_KEYS = frozenset({
    "host",
    "resolvedRealPath",
    "blockId",
    "createdFile",
    "preWriteFileSha256",
    "postWriteFileSha256",
    "entryBytes",
    "entrySha256",
    "separatorBeforeBytes",
    "separatorAfterBytes",
    "editKind",
    "createdInstructionsKey",
    "anchorBeforeEmpty",
    "entryStartOffset",
    "prefixSha256",
    "suffixSha256",
    "prefixLineDigests",
    "opencodeElemIndex",
    "prefixKeyDigests",
    "writerVersion",
    "writtenAt",
    "state",
})
_PENDING_OP_KEYS = frozenset({
    "opId",
    "host",
    "resolvedRealPath",
    "blockId",
    "action",
    "preWriteFileSha256",
    "targetPostWriteFileSha256",
    "entrySha256",
    "tmpPath",
    "startedAt",
    "pendingEntry",
})


def resolve_makakoo() -> str | None:
    """PATH lookup, with ~/.cargo/bin fallback for launchd (restricted PATH)."""
    found = shutil.which("makakoo")
    if found:
        return found
    if FALLBACK_BINARY.exists() and os.access(FALLBACK_BINARY, os.X_OK):
        return str(FALLBACK_BINARY)
    return None


def makakoo_home() -> Path:
    home = os.environ.get("MAKAKOO_HOME") or os.environ.get("HARVEY_HOME")
    if not home:
        home = str(Path.home() / ".makakoo")
    return Path(home)


def memory_state_path() -> Path:
    """HOME-scoped state file independent of MAKAKOO_HOME:
    `${XDG_STATE_HOME:-$HOME/.local/state}/makakoo/memory-infect.json`.
    """
    xdg = os.environ.get("XDG_STATE_HOME", "")
    if xdg and os.path.isabs(xdg):
        base = Path(xdg)
    else:
        base = Path.home() / ".local" / "state"
    return base / "makakoo" / "memory-infect.json"


def _is_nonempty_str(val: Any) -> bool:
    return isinstance(val, str) and bool(val.strip())


def _is_opt_str(val: Any) -> bool:
    return val is None or isinstance(val, str)


def _validate_ledger_entry(entry: Any) -> None:
    if not isinstance(entry, dict) or set(entry.keys()) != _LEDGER_ENTRY_KEYS:
        raise ValueError("memory-infect ledger entry has missing, extra, or non-object fields")
    for k in (
        "host",
        "resolvedRealPath",
        "blockId",
        "postWriteFileSha256",
        "entrySha256",
        "prefixSha256",
        "suffixSha256",
        "writerVersion",
        "writtenAt",
    ):
        if not _is_nonempty_str(entry[k]):
            raise ValueError(f"memory-infect ledger entry field {k!r} must be a non-empty string")
    for k in ("entryBytes", "separatorBeforeBytes", "separatorAfterBytes"):
        if not isinstance(entry[k], str):
            raise ValueError(f"memory-infect ledger entry field {k!r} must be a string")
    if not _is_opt_str(entry["preWriteFileSha256"]):
        raise ValueError("memory-infect ledger entry 'preWriteFileSha256' must be string or null")
    for k in ("createdFile", "createdInstructionsKey", "anchorBeforeEmpty"):
        if type(entry[k]) is not bool:
            raise ValueError(f"memory-infect ledger entry field {k!r} must be a boolean")
    if type(entry["entryStartOffset"]) is not int or entry["entryStartOffset"] < 0:
        raise ValueError("memory-infect ledger entry 'entryStartOffset' must be non-negative int")
    oc_idx = entry["opencodeElemIndex"]
    if oc_idx is not None and (type(oc_idx) is not int or oc_idx < 0):
        raise ValueError("memory-infect ledger entry 'opencodeElemIndex' must be null or non-negative int")
    for k in ("prefixLineDigests", "prefixKeyDigests"):
        if not isinstance(entry[k], list) or not all(isinstance(x, str) for x in entry[k]):
            raise ValueError(f"memory-infect ledger entry field {k!r} must be a list of strings")
    if entry["editKind"] not in ("markdown-block", "opencode-json"):
        raise ValueError(f"memory-infect ledger entry invalid editKind: {entry['editKind']!r}")
    if entry["state"] not in ("owned", "conflict"):
        raise ValueError(f"memory-infect ledger entry invalid state: {entry['state']!r}")


def _validate_pending_op(op: Any) -> None:
    if not isinstance(op, dict) or set(op.keys()) != _PENDING_OP_KEYS:
        raise ValueError("memory-infect pendingOp has missing, extra, or non-object fields")
    for k in ("opId", "host", "resolvedRealPath", "blockId", "entrySha256", "startedAt"):
        if not _is_nonempty_str(op[k]):
            raise ValueError(f"memory-infect pendingOp field {k!r} must be a non-empty string")
    for k in ("preWriteFileSha256", "targetPostWriteFileSha256", "tmpPath"):
        if not _is_opt_str(op[k]):
            raise ValueError(f"memory-infect pendingOp field {k!r} must be string or null")
    if op["action"] not in ("install", "update", "undo"):
        raise ValueError(f"memory-infect pendingOp invalid action: {op['action']!r}")
    if op["pendingEntry"] is not None:
        _validate_ledger_entry(op["pendingEntry"])


def load_memory_state() -> dict[str, Any]:
    """Strictly load and validate v1 HOME-scoped memory-infect state.

    Returns an empty valid v1 dict if the file does not exist. Raises
    ValueError/OSError/json.JSONDecodeError (fail closed) on symlinks,
    non-regular files, unreadable files, malformed JSON, incomplete or
    mistyped v1 fields (including boolean schemaVersion), or unknown versions.
    """
    path = memory_state_path()
    try:
        lst = os.lstat(path)
    except FileNotFoundError:
        return {
            "schemaVersion": MEMORY_STATE_SCHEMA_VERSION,
            "revocations": {},
            "entries": [],
            "pendingOps": [],
        }

    if stat.S_ISLNK(lst.st_mode):
        raise ValueError(f"refusing symlinked memory state file: {path}")
    if not stat.S_ISREG(lst.st_mode):
        raise ValueError(f"refusing non-regular memory state file: {path}")

    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    fd = os.open(str(path), flags)
    try:
        fst = os.fstat(fd)
        if not stat.S_ISREG(fst.st_mode):
            raise ValueError(f"refusing non-regular memory state file: {path}")
        with os.fdopen(fd, "rb") as f:
            raw = f.read().decode("utf-8")
            fd = -1
    finally:
        if fd >= 0:
            os.close(fd)

    data = json.loads(raw)
    if not isinstance(data, dict):
        raise ValueError("memory-infect state root must be a JSON object")
    if set(data.keys()) != _STATE_ROOT_KEYS:
        raise ValueError(
            f"memory-infect state v1 requires exact keys {sorted(_STATE_ROOT_KEYS)}, got {sorted(data.keys())}"
        )
    sv = data["schemaVersion"]
    if type(sv) is not int or sv != MEMORY_STATE_SCHEMA_VERSION:
        raise ValueError(f"unsupported or mistyped memory-infect schemaVersion: {sv!r}")

    revocations = data["revocations"]
    if not isinstance(revocations, dict):
        raise ValueError("memory-infect state 'revocations' must be an object")
    for host_key, rec in revocations.items():
        if not _is_nonempty_str(host_key):
            raise ValueError("memory-infect state revocation key must be a non-empty string")
        if not isinstance(rec, dict) or set(rec.keys()) != _REVOCATION_KEYS:
            raise ValueError(f"memory-infect revocation record for {host_key!r} is incomplete or invalid")
        if not _is_nonempty_str(rec["revokedAt"]) or not _is_nonempty_str(rec["reason"]):
            raise ValueError(f"memory-infect revocation record for {host_key!r} has invalid fields")

    entries = data["entries"]
    if not isinstance(entries, list):
        raise ValueError("memory-infect state 'entries' must be an array")
    for entry in entries:
        _validate_ledger_entry(entry)

    pending_ops = data["pendingOps"]
    if not isinstance(pending_ops, list):
        raise ValueError("memory-infect state 'pendingOps' must be an array")
    for op in pending_ops:
        _validate_pending_op(op)

    return data


def load_revoked_hosts() -> set[str]:
    """Read revoked host IDs from strict HOME-scoped memory-infect state."""
    state = load_memory_state()
    return {str(host).lower() for host in state["revocations"].keys()}


def authorized_memory_only_hosts(state: dict[str, Any]) -> list[str]:
    """Return sorted unique host IDs that have ledger entries and are NOT revoked."""
    revoked = {str(h).lower() for h in state["revocations"].keys()}
    hosts: set[str] = set()
    for entry in state["entries"]:
        h = str(entry["host"]).lower()
        if h not in revoked:
            hosts.add(h)
    return sorted(hosts)


def filter_revoked_memory_drift(
    data: dict,
    revoked_hosts: set[str],
    scoped_hosts: set[str] | None = None,
) -> dict:
    """Filter global verify output to actionable drift on hosts that still have
    an existing global-infect block (Triage #3, Codex P1-3).

    - Revoked hosts are excluded (never touched by global repair).
    - Authorized memory-only hosts are excluded (handled strictly by scoped
      `infect --memory-only --repair --host <id>`).
    - Hosts reporting `bootstrap-missing` have no existing global-infect block
      on disk and are excluded (global repair refreshes drifted existing blocks;
      it never adds an absent or never-infected host).
    """
    scoped = scoped_hosts or set()

    filtered_targets: list[dict] = []
    for target in data.get("targets", []):
        name = str(target.get("name", ""))
        name_lc = name.lower()
        issues = list(target.get("issues", []))
        if name_lc in revoked_hosts or name_lc in scoped or "bootstrap-missing" in issues:
            issues = []
        filtered_targets.append({
            **target,
            "issues": issues,
            "clean": len(issues) == 0,
        })

    dirty_count = sum(1 for t in filtered_targets if not t["clean"])
    out = dict(data)
    out["targets"] = filtered_targets
    out["dirty_count"] = dirty_count
    out["clean"] = dirty_count == 0
    return out


def journal_path() -> Path:
    today = datetime.now().strftime("%Y_%m_%d")
    return makakoo_home() / "data" / "Brain" / "journals" / f"{today}.md"


def append_journal(line: str) -> None:
    path = journal_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "a", encoding="utf-8") as f:
        f.write(line)
        if not line.endswith("\n"):
            f.write("\n")


def run_makakoo(makakoo: str, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [makakoo, *args],
        check=False,
        capture_output=True,
        text=True,
    )


def parse_verify_json(stdout: str) -> dict:
    """Parse `makakoo infect --verify --json` output. Raises on bad shape."""
    data = json.loads(stdout)
    if not isinstance(data, dict) or "clean" not in data or "targets" not in data:
        raise ValueError(f"unexpected verify --json shape: {stdout[:200]}")
    return data


def parse_memory_verify_json(stdout: str) -> dict:
    """Parse `makakoo infect --memory-only --verify --json` output."""
    data = json.loads(stdout)
    if not isinstance(data, dict) or "clean" not in data or not isinstance(data.get("hosts"), list):
        raise ValueError(f"unexpected memory-only verify --json shape: {stdout[:200]}")
    return data


def summarise_drift(data: dict) -> tuple[int, list[str]]:
    """(issue_count, ['cursor (mcp-stale-command)', 'vibe (memory-symlink-broken, ...)'])"""
    dirty_targets = [t for t in data.get("targets", []) if not t.get("clean", True)]
    total_issues = sum(len(t.get("issues", [])) for t in dirty_targets)
    desc = [
        f"{t['name']} ({', '.join(t.get('issues', []))})"
        for t in dirty_targets
    ]
    return total_issues, desc


def _heal_authorized_memory_only_hosts(
    makakoo: str,
    hosts: list[str],
    revoked_hosts: set[str],
) -> tuple[bool, bool, list[str]]:
    """Audit and heal authorized memory-only hosts strictly via the
    consent-checking repair-only operation (`--memory-only --repair --host <id>`).

    Returns `(had_drift, still_dirty, journal_notes)`. Raises RuntimeError /
    ValueError on unparseable output or unexpected exit codes from verify.
    """
    if not hosts:
        return False, False, []

    host_args: list[str] = []
    for h in hosts:
        host_args.extend(["--host", h])

    verify = run_makakoo(makakoo, "infect", "--memory-only", "--verify", "--json", *host_args)
    if verify.returncode not in (0, 1):
        snippet = (verify.stderr or verify.stdout or "<no output>").strip()[:200]
        raise RuntimeError(
            f"makakoo infect --memory-only --verify exited {verify.returncode}: {snippet}"
        )
    report = parse_memory_verify_json(verify.stdout)
    if report.get("clean"):
        return False, False, []

    to_repair: list[str] = []
    unhealable: list[str] = []
    for item in report.get("hosts", []):
        h = str(item.get("host", "")).lower()
        status = str(item.get("status", ""))
        if h in revoked_hosts or status in ("revoked", "revoked-block-present"):
            # Revoked hosts are NEVER healed.
            if status == "revoked-block-present":
                unhealable.append(f"{h} ({status})")
            continue
        if status == "unsupported":
            # Unsupported hosts (e.g. Codex under D15) are never repaired.
            continue
        if status == "missing" or (status == "configured" and item.get("upToDate") is False):
            to_repair.append(h)
        elif status != "configured":
            unhealable.append(f"{h} ({status})")

    notes: list[str] = []
    if to_repair:
        for h in to_repair:
            heal = run_makakoo(makakoo, "infect", "--memory-only", "--repair", "--host", h)
            notes.append(
                f"scoped repair `makakoo infect --memory-only --repair --host {h}` exit {heal.returncode}"
            )
        # Re-verify after scoped repair using full-block hash check.
        post = run_makakoo(makakoo, "infect", "--memory-only", "--verify", "--json", *host_args)
        if post.returncode not in (0, 1):
            return True, True, notes
        try:
            post_report = parse_memory_verify_json(post.stdout)
        except (ValueError, json.JSONDecodeError):
            return True, True, notes
        post_dirty_supported = any(
            str(item.get("status", "")) != "unsupported"
            and (
                str(item.get("status", "")) != "configured"
                or item.get("upToDate") is False
            )
            for item in post_report.get("hosts", [])
        )
        still_dirty = post_dirty_supported or bool(unhealable)
        if unhealable:
            notes.append(f"unhealable memory-only conflicts: {', '.join(unhealable)}")
        return True, still_dirty, notes

    if unhealable:
        notes.append(f"memory-only conflicts (not overwritten): {', '.join(unhealable)}")
        return True, True, notes

    return False, False, []


def tick(makakoo: str) -> int:
    try:
        state = load_memory_state()
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        stamp = datetime.now().strftime("%H:%M:%S")
        append_journal(
            f"- [[Makakoo Watchdog]] revocation state error at {stamp}: {exc}"
        )
        print(
            f"watchdog-infect: failed to load memory revocation state: {exc}",
            file=sys.stderr,
        )
        return 2

    revoked_hosts = {str(host).lower() for host in state["revocations"].keys()}
    scoped_hosts = authorized_memory_only_hosts(state)
    pending_ops = list(state["pendingOps"])

    # Step 1: Authorized memory-only hosts use full-block hash verify and
    # consent-checking repair-only (`--memory-only --repair --host <id>`).
    scoped_had_drift = False
    scoped_still_dirty = False
    scoped_notes: list[str] = []
    if scoped_hosts:
        try:
            scoped_had_drift, scoped_still_dirty, scoped_notes = _heal_authorized_memory_only_hosts(
                makakoo, scoped_hosts, revoked_hosts
            )
        except (RuntimeError, ValueError, json.JSONDecodeError) as exc:
            stamp = datetime.now().strftime("%H:%M:%S")
            append_journal(
                f"- [[Makakoo Watchdog]] memory-only audit failed at {stamp}: {exc}"
            )
            print(f"watchdog-infect: {exc}", file=sys.stderr)
            return 2

    # Triage #3 (Codex P1-3): NEVER run global repair while any memory-only
    # pending operation is unresolved.
    if pending_ops:
        try:
            fresh_state = load_memory_state()
        except (OSError, ValueError, json.JSONDecodeError) as exc:
            stamp = datetime.now().strftime("%H:%M:%S")
            append_journal(
                f"- [[Makakoo Watchdog]] revocation state error at {stamp}: {exc}"
            )
            print(
                f"watchdog-infect: failed to reload memory revocation state: {exc}",
                file=sys.stderr,
            )
            return 2
        if fresh_state["pendingOps"]:
            now = datetime.now().strftime("%H:%M:%S")
            lines = [
                f"- [[Makakoo Watchdog]] skipped global audit at {now}: unresolved memory-only pending operation(s)",
                *[f"  - {note}" for note in scoped_notes],
            ]
            append_journal("\n".join(lines))
            return 1

    # Step 2: Global drift audit — NEVER infer consent from `bootstrap/global.md`.
    # Only refresh non-revoked, non-memory-only hosts that still have an existing
    # global-infect block on disk that drifted (never add absent hosts).
    verify = run_makakoo(makakoo, "infect", "--verify", "--json")
    if verify.returncode not in (0, 1):
        stamp = datetime.now().strftime("%H:%M:%S")
        snippet = (verify.stderr or verify.stdout or "<no output>").strip()[:200]
        append_journal(
            f"- [[Makakoo Watchdog]] audit failed at {stamp}: "
            f"makakoo exit {verify.returncode}: {snippet}"
        )
        print(
            f"watchdog-infect: `makakoo infect --verify --json` exited {verify.returncode}: "
            f"{snippet}",
            file=sys.stderr,
        )
        return 2
    try:
        data = filter_revoked_memory_drift(
            parse_verify_json(verify.stdout), revoked_hosts, set(scoped_hosts)
        )
    except (ValueError, json.JSONDecodeError) as exc:
        stamp = datetime.now().strftime("%H:%M:%S")
        append_journal(
            f"- [[Makakoo Watchdog]] parse error at {stamp}: {exc}"
        )
        print(f"watchdog-infect: verify --json unparseable: {exc}", file=sys.stderr)
        return 2

    if data.get("clean"):
        if scoped_had_drift:
            now = datetime.now().strftime("%H:%M:%S")
            post_state = "STILL DIRTY" if scoped_still_dirty else "clean"
            lines = [
                f"- [[Makakoo Watchdog]] caught memory-only drift at {now}",
                *[f"  - {note}" for note in scoped_notes],
                f"  - Post-heal verify: {post_state}",
            ]
            append_journal("\n".join(lines))
            return 1 if scoped_still_dirty else 0
        # Silent — no journal, no output. Healthy tick.
        return 0

    # Global drift detected on hosts with an existing global-infect block.
    # ALWAYS pass explicit `--target` so absent/revoked/memory-only hosts are
    # never added or clobbered.
    issue_count, drift_desc = summarise_drift(data)
    global_targets = [
        str(t["name"])
        for t in data.get("targets", [])
        if not t.get("clean", True)
        and str(t.get("name", "")).lower() not in revoked_hosts
        and str(t.get("name", "")).lower() not in set(scoped_hosts)
    ]
    if global_targets:
        heal = run_makakoo(makakoo, "infect", "--global", "--target", ",".join(global_targets))
        heal_cmd_desc = f"`makakoo infect --global --target {','.join(global_targets)}`"
    else:
        heal = subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr="")
        heal_cmd_desc = "no-op (no eligible global targets)"

    # Re-verify; retry once to absorb transient FS races.
    post = run_makakoo(makakoo, "infect", "--verify", "--json")
    try:
        post_data = filter_revoked_memory_drift(
            parse_verify_json(post.stdout), revoked_hosts, set(scoped_hosts)
        )
    except (ValueError, json.JSONDecodeError):
        post_data = {"clean": False}
    if not post_data.get("clean"):
        retry = run_makakoo(makakoo, "infect", "--verify", "--json")
        try:
            post_data = filter_revoked_memory_drift(
                parse_verify_json(retry.stdout), revoked_hosts, set(scoped_hosts)
            )
        except (ValueError, json.JSONDecodeError):
            post_data = {"clean": False}

    overall_clean = bool(post_data.get("clean")) and not scoped_still_dirty
    now = datetime.now().strftime("%H:%M:%S")
    critical = "⚠️ critical drift conflict — " if issue_count > MAX_DRIFT_FOR_CRITICAL else ""
    post_state = "clean" if overall_clean else "STILL DIRTY"

    lines = [
        f"- {critical}[[Makakoo Watchdog]] caught infect drift at {now}",
        f"  - Drifted targets: {'; '.join(drift_desc)}",
        *[f"  - {note}" for note in scoped_notes],
        f"  - Ran {heal_cmd_desc}; exit {heal.returncode}",
        f"  - Post-heal verify: {post_state}",
    ]
    append_journal("\n".join(lines))

    return 0 if overall_clean else 1


def main() -> int:
    parser = argparse.ArgumentParser()
    # SANCHO's SubprocessHandler appends `--task <name>`; accept and ignore.
    parser.add_argument("--task", default="watchdog_infect")
    parser.parse_args()

    makakoo = resolve_makakoo()
    if not makakoo:
        stamp = datetime.now().strftime("%H:%M:%S")
        append_journal(
            f"- [[Makakoo Watchdog]] binary not found at {stamp}: "
            "PATH lookup and ~/.cargo/bin/makakoo both missing"
        )
        print(
            "watchdog-infect: `makakoo` binary not on PATH and no ~/.cargo/bin fallback",
            file=sys.stderr,
        )
        return 2

    return tick(makakoo)


if __name__ == "__main__":
    sys.exit(main())
