#!/usr/bin/env python3
"""Keep Headroom auto-compression wired into every agent CLI on this machine.

  headroom-hooks-ensure.py            register what is missing, print a JSON report
  headroom-hooks-ensure.py --check    report only, change nothing

Registers headroom-auto-hook in:
  Claude Code   ~/.claude/settings.json        PostToolUse  Bash
  Codex         ~/.codex/hooks.json            PreToolUse   ^Bash$  (+ trust via codex app-server)
  Antigravity   ~/.gemini/config/hooks.json    PostToolUse  run_command
A CLI whose home folder is absent is skipped. Every edit keeps the rest of the
file as it was and writes a one-time .bak-headroom-auto copy first.

The report also counts compressions in the last 24 h, so a silent stop shows.
"""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

HOME = Path.home()
HOOKS_DIR = Path(__file__).resolve().parent
BIN = HOME / ".local" / "bin"
FRONT = BIN / "headroom-auto-hook"
HOOK_CMD = str(FRONT)
CODEX_CMD = f"{FRONT} --codex"
MARK = "headroom-auto-hook"
STATS = Path(os.environ.get("HEADROOM_STATS_FILE", HOME / ".headroom" / "session_stats.jsonl"))


def backup_once(path: Path) -> None:
    copy = path.with_name(path.name + ".bak-headroom-auto")
    if path.exists() and not copy.exists():
        shutil.copy2(path, copy)


def load_json(path: Path) -> dict | None:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}
    except Exception:
        return None  # unreadable: never overwrite a file we cannot parse


def save_json(path: Path, data: dict) -> None:
    backup_once(path)
    tmp = path.with_name(path.name + ".headroom-tmp")
    tmp.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def has_mark(groups: list) -> bool:
    return any(
        MARK in str(h.get("command", ""))
        for g in groups if isinstance(g, dict)
        for h in g.get("hooks", []) if isinstance(h, dict)
    )


def ensure_links(apply: bool) -> bool:
    ok = True
    for name in ("headroom-auto-hook", "hr"):
        link, target = BIN / name, HOOKS_DIR / name
        if not target.exists():
            ok = False
            continue
        if link.resolve() == target.resolve():
            continue
        ok = False
        if apply:
            BIN.mkdir(parents=True, exist_ok=True)
            if link.is_symlink() or not link.exists():
                link.unlink(missing_ok=True)
                link.symlink_to(target)
                ok = True
    return ok


def ensure_claude(apply: bool) -> str:
    if not (HOME / ".claude").is_dir():
        return "absent"
    path = HOME / ".claude" / "settings.json"
    data = load_json(path)
    if data is None:
        return "unreadable"
    post = data.setdefault("hooks", {}).setdefault("PostToolUse", [])
    if has_mark(post):
        return "ok"
    if not apply:
        return "missing"
    post.append({"matcher": "Bash", "hooks": [{"type": "command", "command": HOOK_CMD, "timeout": 15}]})
    save_json(path, data)
    return "added"


def ensure_agy(apply: bool) -> str:
    if not (HOME / ".gemini").is_dir():
        return "absent"
    path = HOME / ".gemini" / "config" / "hooks.json"
    data = load_json(path)
    if data is None:
        return "unreadable"
    entry = data.get("headroom-auto")
    if isinstance(entry, dict) and entry.get("enabled", True) and has_mark(entry.get("PostToolUse", [])):
        return "ok"
    if not apply:
        return "missing"
    path.parent.mkdir(parents=True, exist_ok=True)
    data["headroom-auto"] = {
        "PostToolUse": [
            {"matcher": "run_command", "hooks": [{"type": "command", "command": HOOK_CMD, "timeout": 15}]}
        ]
    }
    save_json(path, data)
    return "added"


def codex_trust(codex: str) -> str:
    """Trust our hook the way the Codex TUI's 'Trust all' does, via codex app-server."""
    proc = subprocess.Popen(
        [codex, "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, text=True, bufsize=1,
    )
    deadline = time.time() + 60
    next_id = [0]

    def request(method: str, params: dict) -> dict:
        next_id[0] += 1
        rid = next_id[0]
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}) + "\n")
        proc.stdin.flush()
        while time.time() < deadline:
            line = proc.stdout.readline()
            if not line:
                raise RuntimeError("codex app-server closed")
            try:
                msg = json.loads(line)
            except Exception:
                continue
            if msg.get("id") == rid:
                if "error" in msg:
                    raise RuntimeError(str(msg["error"])[:200])
                return msg.get("result") or {}
        raise RuntimeError("codex app-server timed out")

    def ours(result: dict) -> list[dict]:
        found = []
        for entry in result.get("data", []) or []:
            for hook in entry.get("hooks", []) or []:
                if MARK in str(hook.get("command", "")) and hook.get("key") not in {h.get("key") for h in found}:
                    found.append(hook)
        return found

    try:
        request("initialize", {"clientInfo": {"name": "headroom_hooks_ensure", "title": "Headroom", "version": "1"}})
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "initialized"}) + "\n")
        proc.stdin.flush()
        listed = ours(request("hooks/list", {"cwds": [str(HOME)]}))
        if not listed:
            return "not-listed"
        pending = {h["key"]: {"trusted_hash": h["currentHash"]} for h in listed
                   if h.get("trustStatus") not in (None, "trusted") and h.get("currentHash")}
        if pending:
            request("config/batchWrite", {
                "edits": [{"keyPath": "hooks.state", "value": pending, "mergeStrategy": "upsert"}],
                "reloadUserConfig": True,
            })
            listed = ours(request("hooks/list", {"cwds": [str(HOME)]}))
        if not all(h.get("trustStatus") in (None, "trusted") for h in listed):
            return "untrusted"
        return "trust-added" if pending else "trusted"
    except Exception as error:
        return f"trust-error: {error}"
    finally:
        try:
            proc.kill()
        except Exception:
            pass


def ensure_codex(apply: bool) -> str:
    if not (HOME / ".codex").is_dir():
        return "absent"
    path = HOME / ".codex" / "hooks.json"
    data = load_json(path)
    if data is None:
        return "unreadable"
    pre = data.setdefault("hooks", {}).setdefault("PreToolUse", [])
    state = "ok"
    if not has_mark(pre):
        if not apply:
            return "missing"
        pre.append({"matcher": "^Bash$", "hooks": [{"type": "command", "command": CODEX_CMD, "timeout": 15}]})
        save_json(path, data)
        state = "added"
    codex = shutil.which("codex")
    if not codex:
        return state + ", codex not on PATH"
    if not apply:
        return state
    return f"{state}, {codex_trust(codex)}"


def usage_last_24h() -> dict:
    since = time.time() - 86400
    counts = {"compress": 0, "retrieve": 0, "tokens_saved": 0}
    try:
        with open(STATS, encoding="utf-8") as handle:
            for line in handle:
                try:
                    row = json.loads(line)
                except Exception:
                    continue
                if row.get("timestamp", 0) < since:
                    continue
                kind = row.get("type")
                if kind in counts:
                    counts[kind] += 1
                if kind == "compress":
                    counts["tokens_saved"] += max(0, row.get("input_tokens", 0) - row.get("output_tokens", 0))
    except FileNotFoundError:
        pass
    return counts


def headroom_ok() -> bool:
    exe = shutil.which("headroom") or str(BIN / "headroom")
    try:
        # version, not compress: a probe compress would count as real use.
        out = subprocess.run([exe, "version"], capture_output=True, text=True, timeout=20)
        return out.returncode == 0
    except Exception:
        return False


def main() -> int:
    apply = "--check" not in sys.argv
    report = {
        "headroom": headroom_ok(),
        "links": ensure_links(apply),
        "claude": ensure_claude(apply),
        "codex": ensure_codex(apply),
        "antigravity": ensure_agy(apply),
        "last_24h": usage_last_24h(),
    }
    print(json.dumps(report))
    broken = not report["headroom"] or any(
        str(report[k]).startswith(("missing", "unreadable")) or "error" in str(report[k]) or "untrusted" in str(report[k])
        for k in ("claude", "codex", "antigravity")
    )
    return 1 if broken else 0


if __name__ == "__main__":
    sys.exit(main())
