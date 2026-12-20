"""headroom-hooks-ensure.py treats any headroom-auto-hook as present.

SleepBanana Desktop installs its own copy of the hook. When one is already
registered, Makakoo must not add a second (double compression), and Codex trust
is only ever granted to Makakoo's own exact command.
"""
from __future__ import annotations

import importlib.util
import json
import os
import stat
import sys
import textwrap
from pathlib import Path

import pytest

ENSURE = Path(__file__).resolve().parents[1] / "hooks" / "headroom-hooks-ensure.py"
APP_HOOK = "'/Users/u/Library/Application Support/SleepBanana/hooks/headroom-auto-hook'"


@pytest.fixture()
def ensure(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    spec = importlib.util.spec_from_file_location("headroom_hooks_ensure_under_test", ENSURE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    assert module.HOME == tmp_path
    return module


def write(path: Path, data: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data), encoding="utf-8")


def hook(command: str) -> dict:
    return {"type": "command", "command": command, "timeout": 15}


@pytest.mark.parametrize(
    "command, marked",
    [
        ("/home/u/.local/bin/headroom-auto-hook", True),
        ("/home/u/.local/bin/headroom-auto-hook --codex", True),
        (APP_HOOK + " --codex", True),
        ("headroom-auto-hook", True),
        ("/bin/echo headroom-auto-hook", False),
        ("/usr/local/bin/my-headroom-auto-hook-wrapper", False),
        ("'unbalanced", False),
        ("", False),
    ],
)
def test_marked_commands(ensure, command, marked):
    assert ensure.is_marked(command) is marked


def test_claude_accepts_the_apps_hook(ensure, tmp_path):
    settings = tmp_path / ".claude" / "settings.json"
    write(settings, {"hooks": {"PostToolUse": [{"matcher": "Bash", "hooks": [hook(APP_HOOK)]}]}})
    before = settings.read_text()
    assert ensure.ensure_claude(apply=True) == "ok"
    assert settings.read_text() == before


def test_agy_accepts_any_named_entry_with_the_hook(ensure, tmp_path):
    path = tmp_path / ".gemini" / "config" / "hooks.json"
    write(path, {"sleepbanana-headroom": {"PostToolUse": [{"matcher": "run_command", "hooks": [hook(APP_HOOK)]}]}})
    before = path.read_text()
    assert ensure.ensure_agy(apply=True) == "ok"
    assert path.read_text() == before


def test_agy_adds_its_own_when_the_other_entry_is_disabled(ensure, tmp_path):
    path = tmp_path / ".gemini" / "config" / "hooks.json"
    write(
        path,
        {
            "sleepbanana-headroom": {
                "enabled": False,
                "PostToolUse": [{"matcher": "run_command", "hooks": [hook(APP_HOOK)]}],
            },
            "other": {"PostToolUse": [{"matcher": "run_command", "hooks": [hook("/bin/true")]}]},
        },
    )
    assert ensure.ensure_agy(apply=True) == "added"
    data = json.loads(path.read_text())
    assert data["headroom-auto"]["PostToolUse"][0]["hooks"][0]["command"] == ensure.HOOK_CMD
    assert data["other"]["PostToolUse"][0]["hooks"][0]["command"] == "/bin/true"


FAKE_CODEX = textwrap.dedent(
    """\
    #!{python}
    import json, sys
    hooks = json.loads({hooks!r})
    log = {log!r}
    for line in sys.stdin:
        msg = json.loads(line)
        if "id" not in msg:
            continue
        method = msg.get("method")
        result = {{}}
        if method == "hooks/list":
            result = {{"data": [{{"hooks": hooks}}]}}
        elif method == "config/batchWrite":
            with open(log, "a") as handle:
                handle.write(json.dumps(msg["params"]) + "\\n")
            trusted = msg["params"]["edits"][0]["value"]
            for h in hooks:
                if h["key"] in trusted:
                    h["trustStatus"] = "trusted"
        print(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": result}}), flush=True)
    """
)


def fake_codex(tmp_path: Path, hooks: list[dict]) -> tuple[str, Path]:
    log = tmp_path / "batchwrite.log"
    script = tmp_path / "codex"
    script.write_text(FAKE_CODEX.format(python=sys.executable, hooks=json.dumps(hooks), log=str(log)))
    script.chmod(script.stat().st_mode | stat.S_IXUSR)
    return str(script), log


def test_codex_trust_is_granted_only_to_our_exact_command(ensure, tmp_path):
    hooks = [
        {"key": "ours", "command": ensure.CODEX_CMD, "trustStatus": "untrusted", "currentHash": "sha256:a"},
        {"key": "app", "command": APP_HOOK + " --codex", "trustStatus": "untrusted", "currentHash": "sha256:b"},
    ]
    codex, log = fake_codex(tmp_path, hooks)
    # The app's hook stays untrusted: reported, never granted from here.
    assert ensure.codex_trust(codex) == "untrusted"
    edits = [json.loads(line) for line in log.read_text().splitlines()]
    assert len(edits) == 1
    assert edits[0]["edits"][0]["value"] == {"ours": {"trusted_hash": "sha256:a"}}


def test_codex_reports_the_apps_trusted_hook(ensure, tmp_path):
    hooks = [{"key": "app", "command": APP_HOOK + " --codex", "trustStatus": "trusted", "currentHash": "sha256:b"}]
    codex, log = fake_codex(tmp_path, hooks)
    assert ensure.codex_trust(codex) == "trusted"
    assert not log.exists()


def test_codex_does_not_add_a_second_hook(ensure, tmp_path, monkeypatch):
    path = tmp_path / ".codex" / "hooks.json"
    write(path, {"hooks": {"PreToolUse": [{"matcher": "^Bash$", "hooks": [hook(APP_HOOK + " --codex")]}]}})
    before = path.read_text()
    monkeypatch.setattr(ensure, "find_codex", lambda: None)
    assert ensure.ensure_codex(apply=True) == "ok, codex not on PATH"
    assert path.read_text() == before


def test_agy_survives_odd_foreign_entries(ensure, tmp_path):
    path = tmp_path / ".gemini" / "config" / "hooks.json"
    write(
        path,
        {
            "not-a-dict": "x",
            "post-not-a-list": {"PostToolUse": {"matcher": "run_command"}},
            "hooks-null": {"PostToolUse": [{"matcher": "run_command", "hooks": None}]},
            "hooks-number": {"PostToolUse": [{"matcher": "run_command", "hooks": 3}, "junk"]},
            "enabled-null": {"enabled": None, "PostToolUse": [{"hooks": [None, 1, hook("/bin/true")]}]},
        },
    )
    assert ensure.ensure_agy(apply=True) == "added"
    data = json.loads(path.read_text())
    assert data["headroom-auto"]["PostToolUse"][0]["hooks"][0]["command"] == ensure.HOOK_CMD
    assert data["hooks-null"] == {"PostToolUse": [{"matcher": "run_command", "hooks": None}]}


def test_claude_survives_null_hooks(ensure, tmp_path):
    settings = tmp_path / ".claude" / "settings.json"
    write(settings, {"hooks": {"PostToolUse": [{"matcher": "Bash", "hooks": None}]}})
    assert ensure.ensure_claude(apply=True) == "added"
