"""watchdog-headroom: journals repairs and problems once a day, silent when healthy."""
import importlib.util
import json
import os
import time
from datetime import datetime
from pathlib import Path

import pytest

SPEC = importlib.util.spec_from_file_location("watchdog", Path(__file__).resolve().parents[1] / "watchdog.py")


@pytest.fixture
def env(tmp_path, monkeypatch):
    home, mk = tmp_path / "home", tmp_path / "makakoo"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("MAKAKOO_HOME", str(mk))
    hooks = mk / "plugins" / "tool-headroom" / "hooks"
    hooks.mkdir(parents=True)
    module = importlib.util.module_from_spec(SPEC)
    SPEC.loader.exec_module(module)
    module.HOME = home

    def ensure_reports(report: dict):
        (hooks / "headroom-hooks-ensure.py").write_text(f"print({json.dumps(json.dumps(report))})\n")

    def journal_text() -> str:
        path = mk / "data" / "Brain" / "journals" / f"{datetime.now():%Y_%m_%d}.md"
        return path.read_text() if path.exists() else ""

    def agent_sessions(n: int):
        logs = home / ".claude" / "projects" / "p"
        logs.mkdir(parents=True, exist_ok=True)
        for i in range(n):
            (logs / f"s{i}.jsonl").write_text("{}")

    return module, ensure_reports, journal_text, agent_sessions


HEALTHY = {"headroom": True, "links": True, "claude": "ok", "codex": "ok, trusted",
           "antigravity": "ok", "last_24h": {"compress": 40, "retrieve": 2, "tokens_saved": 90000}}


def test_healthy_is_silent(env):
    module, ensure_reports, journal_text, agent_sessions = env
    ensure_reports(HEALTHY)
    agent_sessions(5)
    assert module.tick() == 0
    assert journal_text() == ""


def test_repair_is_journaled_once_per_day(env):
    module, ensure_reports, journal_text, _ = env
    ensure_reports({**HEALTHY, "claude": "added", "antigravity": "added", "codex": "added, trust-added"})
    assert module.tick() == 0
    assert module.tick() == 0
    assert journal_text().count("re-registered auto-compression hooks for antigravity, claude, codex") == 1


def test_zero_use_while_agents_ran_is_a_problem(env):
    module, ensure_reports, journal_text, agent_sessions = env
    ensure_reports({**HEALTHY, "last_24h": {"compress": 0, "retrieve": 0, "tokens_saved": 0}})
    agent_sessions(4)
    assert module.tick() == 1
    assert "0 compressions in 24 h while 4 agent sessions ran" in journal_text()


def test_idle_machine_with_zero_use_is_fine(env):
    module, ensure_reports, journal_text, _ = env
    ensure_reports({**HEALTHY, "last_24h": {"compress": 0, "retrieve": 0, "tokens_saved": 0}})
    assert module.tick() == 0
    assert journal_text() == ""


def test_untrusted_codex_and_missing_binary_are_problems(env):
    module, ensure_reports, journal_text, _ = env
    ensure_reports({**HEALTHY, "headroom": False, "codex": "ok, untrusted"})
    assert module.tick() == 1
    text = journal_text()
    assert "codex: ok, untrusted" in text and "headroom binary does not run" in text


def test_missing_tool_headroom(env):
    module, _, _, _ = env
    (Path(os.environ["MAKAKOO_HOME"]) / "plugins" / "tool-headroom" / "hooks" / "headroom-hooks-ensure.py").unlink(missing_ok=True)
    assert module.tick() == 2
