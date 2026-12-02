"""Regression tests for CW-4.1 durable revocation and strict state validation
in the legacy Python global infector (`lib-harvey-core`).
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

import pytest

SRC_DIR = Path(__file__).resolve().parents[1] / "src"
if str(SRC_DIR) not in sys.path:
    sys.path.insert(0, str(SRC_DIR))

from core.orchestration import infect as py_infect  # noqa: E402
from core.orchestration import infect_global  # noqa: E402
from core.orchestration.infect_global import GlobalInfector, SlotStatus  # noqa: E402


def _write_state(state_dir: Path, payload: object) -> Path:
    mk_dir = state_dir / "makakoo"
    mk_dir.mkdir(parents=True, exist_ok=True)
    path = mk_dir / "memory-infect.json"
    path.write_text(json.dumps(payload), encoding="utf-8")
    return path


def _valid_v1_state(revoked_hosts: list[str]) -> dict:
    return {
        "schemaVersion": 1,
        "revocations": {
            h: {"revokedAt": "2026-12-02T12:00:00Z", "reason": "uninfect-memory-only"}
            for h in revoked_hosts
        },
        "entries": [],
        "pendingOps": [],
    }


def _setup_sandbox(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> tuple[Path, Path, Path]:
    home = tmp_path / "home"
    mh = tmp_path / "makakoo"
    xdg_state = tmp_path / "xdg_state"
    home.mkdir()
    mh.mkdir()
    xdg_state.mkdir()
    (home / ".claude").mkdir()
    (home / ".gemini").mkdir()
    (home / ".codex").mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("MAKAKOO_HOME", str(mh))
    monkeypatch.setenv("HARVEY_HOME", str(mh))
    monkeypatch.setenv("XDG_STATE_HOME", str(xdg_state))
    return home, mh, xdg_state


def test_python_global_infector_honors_revocation_by_host_and_destination_path(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home, mh, xdg_state = _setup_sandbox(tmp_path, monkeypatch)
    _write_state(xdg_state, _valid_v1_state(["claude"]))

    # Also register a dynamic host aliasing Claude's slot via symlink or path.
    alias_dir = home / ".claude-alias"
    alias_dir.mkdir()
    (alias_dir / "CLAUDE.md").symlink_to(home / ".claude" / "CLAUDE.md")
    (home / ".claude" / "CLAUDE.md").write_text("# User Claude\n", encoding="utf-8")
    (mh / "config").mkdir(parents=True, exist_ok=True)
    (mh / "config" / "cli_registry.json").write_text(
        json.dumps(
            {
                "version": 1,
                "hosts": [
                    {
                        "name": "claude-mirror",
                        "config_dir": ".claude-alias",
                        "context_file": "CLAUDE.md",
                    }
                ],
            }
        ),
        encoding="utf-8",
    )

    infector = GlobalInfector(home=home)
    results = infector.install_all(skip_missing=True)

    by_label = {r.label: r for r in results}
    assert by_label["claude-code"].status == SlotStatus.SKIPPED
    assert "revoked" in by_label["claude-code"].error.lower()
    assert by_label["claude-mirror"].status == SlotStatus.SKIPPED
    assert "revoked" in by_label["claude-mirror"].error.lower()
    assert (home / ".claude" / "CLAUDE.md").read_text(encoding="utf-8") == "# User Claude\n"

    # Non-revoked host still installs normally.
    assert by_label["gemini-cli"].status == SlotStatus.INSTALLED
    assert "harvey:infect-global" in (home / ".gemini" / "GEMINI.md").read_text(encoding="utf-8")


@pytest.mark.parametrize(
    "bad_payload",
    [
        {"schemaVersion": 1},
        {"schemaVersion": True, "revocations": {}, "entries": "bad", "pendingOps": []},
        {"schemaVersion": 1, "revocations": {}, "entries": "bad", "pendingOps": []},
        {"schemaVersion": 1, "revocations": {"claude": "bad"}, "entries": [], "pendingOps": []},
        {"schemaVersion": 2, "revocations": {}, "entries": [], "pendingOps": []},
    ],
)
def test_python_global_infector_fails_closed_on_invalid_state(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, bad_payload: object
) -> None:
    home, _mh, xdg_state = _setup_sandbox(tmp_path, monkeypatch)
    _write_state(xdg_state, bad_payload)

    rc = py_infect.cmd_global(argparse.Namespace(dry_run=False, quiet=True))
    assert rc == 2, f"expected fail-closed exit 2 for {bad_payload!r}"
    assert not (home / ".claude" / "CLAUDE.md").exists()
    assert not (home / ".gemini" / "GEMINI.md").exists()


def test_python_global_infector_revocation_survives_makakoo_home_change(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home, _mh1, xdg_state = _setup_sandbox(tmp_path, monkeypatch)
    _write_state(xdg_state, _valid_v1_state(["codex"]))

    # Switch MAKAKOO_HOME to a brand new directory; HOME/XDG_STATE_HOME stays the same.
    mh2 = tmp_path / "makakoo-second"
    mh2.mkdir()
    monkeypatch.setenv("MAKAKOO_HOME", str(mh2))
    monkeypatch.setenv("HARVEY_HOME", str(mh2))

    infector = GlobalInfector(home=home)
    results = infector.install_all(skip_missing=True)
    by_label = {r.label: r for r in results}
    assert by_label["codex"].status == SlotStatus.SKIPPED
    assert not (home / ".codex" / "instructions.md").exists()
    assert not (home / "AGENTS.md").exists()
