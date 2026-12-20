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
Any headroom-auto-hook already registered (for example the one SleepBanana Desktop
installs) counts as present, so the two never compress the same output twice.
Codex trust is only ever granted to this script's own command; another
headroom-auto-hook's trust is reported, left to whoever installed it.

The report also counts compressions in the last 24 h, so a silent stop shows.
"""
from __future__ import annotations

import contextlib
import fcntl
import glob
import json
import os
import select
import shlex
import shutil
import subprocess
import sys
import tempfile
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
    """The file's object, {} when absent, None when it is not a JSON object."""
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}
    except Exception:
        return None  # never overwrite a file we cannot parse
    return data if isinstance(data, dict) else None


def save_json(path: Path, data: dict) -> None:
    """Write through a symlink, keep the file's mode, replace atomically."""
    target = path.resolve()
    target.parent.mkdir(parents=True, exist_ok=True)
    backup_once(target)
    mode = target.stat().st_mode & 0o7777 if target.exists() else 0o600
    fd, tmp = tempfile.mkstemp(dir=target.parent, prefix=f".{target.name}.", suffix=".headroom-tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(json.dumps(data, indent=2, ensure_ascii=False) + "\n")
        os.chmod(tmp, mode)
        os.replace(tmp, target)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp)
        raise


def event_list(data: dict, *keys: str) -> list | None:
    """data[k1][k2]... as a list, created when absent; None when the shape is foreign."""
    node = data
    for key in keys[:-1]:
        child = node.setdefault(key, {})
        if not isinstance(child, dict):
            return None
        node = child
    leaf = node.setdefault(keys[-1], [])
    return leaf if isinstance(leaf, list) else None


@contextlib.contextmanager
def locked():
    """One writer at a time (installer and watchdog may overlap)."""
    lock_dir = HOME / ".headroom"
    lock_dir.mkdir(parents=True, exist_ok=True)
    with open(lock_dir / "hooks-ensure.lock", "w") as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(handle, fcntl.LOCK_UN)


def is_marked(command: object) -> bool:
    """A headroom-auto-hook command, ours or another installer's (e.g. SleepBanana's)."""
    try:
        parts = shlex.split(str(command or ""))
    except ValueError:
        return False
    return bool(parts) and os.path.basename(parts[0]) == MARK


def has_mark(groups: list) -> bool:
    return any(
        is_marked(h.get("command"))
        for g in groups if isinstance(g, dict)
        for h in (g.get("hooks") if isinstance(g.get("hooks"), list) else ())
        if isinstance(h, dict)
    )


def ensure_links(apply: bool) -> bool:
    ok = True
    for name in ("headroom-auto-hook", "hr"):
        link, target = BIN / name, HOOKS_DIR / name
        if not target.exists():
            ok = False
            continue
        if link.is_symlink() and link.resolve() == target.resolve():
            continue
        if apply and (link.is_symlink() or not link.exists()):
            BIN.mkdir(parents=True, exist_ok=True)
            link.unlink(missing_ok=True)
            link.symlink_to(target)
            continue
        ok = False  # missing in check mode, or a foreign regular file we leave alone
    return ok


def ensure_claude(apply: bool) -> str:
    if not (HOME / ".claude").is_dir():
        return "absent"
    path = HOME / ".claude" / "settings.json"
    data = load_json(path)
    if data is None:
        return "unreadable"
    post = event_list(data, "hooks", "PostToolUse")
    if post is None:
        return "unreadable"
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
    # Hooks are named entries; any enabled one carrying the hook counts (ours is "headroom-auto").
    for entry in data.values():
        if isinstance(entry, dict) and entry.get("enabled", True) is not False:
            post = entry.get("PostToolUse")
            if isinstance(post, list) and has_mark(post):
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
    proc = subprocess.Popen([codex, "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL, bufsize=0)
    deadline = time.time() + 60
    pending_bytes = bytearray()
    next_id = [0]

    def send(message: dict) -> None:
        proc.stdin.write((json.dumps(message) + "\n").encode())
        proc.stdin.flush()

    def next_line() -> bytes:
        while b"\n" not in pending_bytes:
            remaining = deadline - time.time()
            ready, _, _ = select.select([proc.stdout], [], [], max(0.0, remaining))
            if not ready:
                raise RuntimeError("codex app-server timed out")
            chunk = os.read(proc.stdout.fileno(), 65536)
            if not chunk:
                raise RuntimeError("codex app-server closed")
            pending_bytes.extend(chunk)
        line, _, rest = bytes(pending_bytes).partition(b"\n")
        pending_bytes[:] = rest
        return line

    def request(method: str, params: dict) -> dict:
        next_id[0] += 1
        rid = next_id[0]
        send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        while True:
            try:
                msg = json.loads(next_line())
            except ValueError:
                continue
            if msg.get("id") == rid:
                if "error" in msg:
                    raise RuntimeError(str(msg["error"])[:200])
                return msg.get("result") or {}

    def ours(result: dict) -> list[dict]:
        """Every headroom-auto-hook Codex lists; only our exact command is ever trusted here."""
        found, keys = [], set()
        for entry in result.get("data", []) or []:
            for hook in entry.get("hooks", []) or []:
                if is_marked(hook.get("command")) and hook.get("key") not in keys:
                    keys.add(hook.get("key"))
                    found.append(hook)
        return found

    try:
        request("initialize", {"clientInfo": {"name": "headroom_hooks_ensure", "title": "Headroom", "version": "1"}})
        send({"jsonrpc": "2.0", "method": "initialized"})
        listed = ours(request("hooks/list", {"cwds": [str(HOME)]}))
        if not listed:
            return "not-listed"
        pending = {h["key"]: {"trusted_hash": h["currentHash"]} for h in listed
                   if str(h.get("command", "")).strip() == CODEX_CMD
                   and h.get("trustStatus") not in (None, "trusted") and h.get("currentHash")}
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
        with contextlib.suppress(Exception):
            proc.kill()
            proc.wait(timeout=5)


def find_codex() -> str | None:
    found = shutil.which("codex")
    if found:
        return found
    for candidate in ("/opt/homebrew/bin/codex", "/usr/local/bin/codex", str(BIN / "codex"),
                      *sorted(glob.glob(str(HOME / ".nvm/versions/node/*/bin/codex")), reverse=True)):
        if os.access(candidate, os.X_OK):
            return candidate
    return None


def ensure_codex(apply: bool) -> str:
    if not (HOME / ".codex").is_dir():
        return "absent"
    path = HOME / ".codex" / "hooks.json"
    data = load_json(path)
    if data is None:
        return "unreadable"
    pre = event_list(data, "hooks", "PreToolUse")
    if pre is None:
        return "unreadable"
    state = "ok"
    if not has_mark(pre):
        if not apply:
            return "missing"
        pre.append({"matcher": "^Bash$", "hooks": [{"type": "command", "command": CODEX_CMD, "timeout": 15}]})
        save_json(path, data)
        state = "added"
    codex = find_codex()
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
    exe = shutil.which("headroom") or next(
        (c for c in (str(BIN / "headroom"), "/opt/homebrew/bin/headroom", "/usr/local/bin/headroom",
                     *sorted(glob.glob(str(HOME / "Library/Python/*/bin/headroom")), reverse=True))
         if os.access(c, os.X_OK)), "headroom")
    try:
        # version, not compress: a probe compress would count as real use.
        out = subprocess.run([exe, "version"], capture_output=True, text=True, timeout=20)
        return out.returncode == 0
    except Exception:
        return False


def main() -> int:
    apply = "--check" not in sys.argv
    with locked():
        report = {
            "headroom": headroom_ok(),
            "links": ensure_links(apply),
            "claude": ensure_claude(apply),
            "codex": ensure_codex(apply),
            "antigravity": ensure_agy(apply),
            "last_24h": usage_last_24h(),
        }
    print(json.dumps(report))
    return 1 if problems(report) else 0


def problems(report: dict) -> list[str]:
    """What is broken in a report; the watchdog journals the same list."""
    found = []
    if not report.get("headroom"):
        found.append("headroom binary does not run")
    if not report.get("links"):
        found.append("~/.local/bin hook links missing or foreign")
    for cli in ("claude", "codex", "antigravity"):
        state = str(report.get(cli))
        if state.startswith(("missing", "unreadable")) or any(
            bad in state for bad in ("error", "untrusted", "not-listed", "not on PATH")
        ):
            found.append(f"{cli}: {state}")
    return found


if __name__ == "__main__":
    sys.exit(main())
