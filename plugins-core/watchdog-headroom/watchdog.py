#!/usr/bin/env python3
"""SANCHO watchdog: Headroom must stay wired in and in use.

Every 6 h it runs tool-headroom's headroom-hooks-ensure.py, which re-registers
the auto-compression hooks in Claude Code, Codex and Antigravity when another
tool rewrote their config files. It then compares Headroom's last 24 h of
compressions with agent activity: agents that ran with zero compressions means
Headroom has stopped working, the failure this watchdog exists for
(2026-12-11..19 went unnoticed).

Writes one Brain journal line when it repaired something or found a problem,
at most once per day per message. Silent when all is well.

Exit codes: 0 healthy or repaired, 1 problem left, 2 tool-headroom missing.
"""
from __future__ import annotations

import glob
import json
import os
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path

HOME = Path.home()


def makakoo_home() -> Path:
    home = os.environ.get("MAKAKOO_HOME") or os.environ.get("HARVEY_HOME")
    return Path(home) if home else HOME / ".makakoo"


def ensure_script() -> Path:
    return makakoo_home() / "plugins" / "tool-headroom" / "hooks" / "headroom-hooks-ensure.py"


def state_file() -> Path:
    return makakoo_home() / "state" / "watchdog-headroom" / "last-journal.json"


def journal(line: str) -> None:
    """Append once per day per distinct message."""
    today = datetime.now().strftime("%Y_%m_%d")
    seen_path = state_file()
    try:
        seen = json.loads(seen_path.read_text())
    except Exception:
        seen = {}
    if seen.get(line) == today:
        return
    path = makakoo_home() / "data" / "Brain" / "journals" / f"{today}.md"
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(f"- [[Headroom]] watchdog: {line}\n")
    seen[line] = today
    seen_path.parent.mkdir(parents=True, exist_ok=True)
    seen_path.write_text(json.dumps(seen))


def agent_sessions_last_24h() -> int:
    since = time.time() - 86400
    patterns = [
        HOME / ".claude" / "projects" / "*" / "*.jsonl",
        HOME / ".codex" / "sessions" / "*" / "*" / "*" / "*.jsonl",
        HOME / ".gemini" / "antigravity-cli" / "brain" / "*" / ".system_generated" / "logs" / "transcript.jsonl",
    ]
    count = 0
    for pattern in patterns:
        for name in glob.iglob(str(pattern)):
            try:
                if os.path.getmtime(name) >= since:
                    count += 1
            except OSError:
                pass
    return count


def tick() -> int:
    script = ensure_script()
    if not script.exists():
        print(json.dumps({"status": "tool-headroom missing", "path": str(script)}))
        return 2
    try:
        run = subprocess.run([sys.executable, str(script)], capture_output=True, text=True, timeout=180)
    except subprocess.TimeoutExpired:
        journal("PROBLEM — hook check timed out after 180 s")
        print(json.dumps({"status": "ensure timed out"}))
        return 1
    try:
        report = json.loads(run.stdout.strip().splitlines()[-1])
    except Exception:
        journal(f"hook check failed to run: {run.stderr.strip()[:160] or 'no output'}")
        print(json.dumps({"status": "ensure failed", "stderr": run.stderr[-300:]}))
        return 1

    clis = {k: str(report.get(k)) for k in ("claude", "codex", "antigravity")}
    repaired = sorted(k for k, v in clis.items() if v.startswith("added") or "trust-added" in v)
    problems = sorted(f"{k}: {v}" for k, v in clis.items()
                      if v.startswith(("missing", "unreadable"))
                      or any(bad in v for bad in ("error", "untrusted", "not-listed", "not on PATH")))
    if not report.get("headroom"):
        problems.append("headroom binary does not run")
    if not report.get("links"):
        problems.append("~/.local/bin hook links missing or foreign")
    if repaired:
        journal(f"re-registered auto-compression hooks for {', '.join(repaired)}")

    sessions = agent_sessions_last_24h()
    compressions = (report.get("last_24h") or {}).get("compress", 0)
    if sessions >= 3 and compressions == 0:
        problems.append(f"0 compressions in 24 h while {sessions} agent sessions ran")
    for problem in problems:
        journal(f"PROBLEM — {problem}")

    print(json.dumps({"status": "problem" if problems else "ok", "repaired": repaired,
                      "problems": problems, "sessions_24h": sessions, **report}))
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(tick())
