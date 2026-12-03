"""Unit tests for watchdog-infect.

Mocks `makakoo` subprocess calls via monkey-patching `run_makakoo` so
tests never spawn a real binary. Each test verifies the exit code +
journal side effect (or lack thereof) for one path through `tick`.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent.parent))

import watchdog  # noqa: E402


def _cp(stdout: str = "", returncode: int = 0, stderr: str = "") -> subprocess.CompletedProcess[str]:
    return subprocess.CompletedProcess(
        args=[], returncode=returncode, stdout=stdout, stderr=stderr
    )


def _clean_payload() -> str:
    return json.dumps({
        "clean": True,
        "dirty_count": 0,
        "targets": [
            {"name": "claude", "clean": True, "issues": []},
            {"name": "cursor", "clean": True, "issues": []},
        ],
    })


def _dirty_payload(issues: dict[str, list[str]]) -> str:
    targets = [
        {
            "name": name,
            "clean": not iss,
            "issues": iss,
        }
        for name, iss in issues.items()
    ]
    return json.dumps({
        "clean": all(t["clean"] for t in targets),
        "dirty_count": sum(1 for t in targets if not t["clean"]),
        "targets": targets,
    })


@pytest.fixture
def fake_home(tmp_path, monkeypatch):
    home = tmp_path / "home"
    mh = tmp_path / "makakoo"
    home.mkdir()
    mh.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("XDG_STATE_HOME", raising=False)
    monkeypatch.setenv("MAKAKOO_HOME", str(mh))
    monkeypatch.setenv("HARVEY_HOME", str(mh))
    return home


@pytest.fixture
def journal_after(fake_home):
    def _read() -> str:
        p = watchdog.journal_path()
        return p.read_text() if p.exists() else ""
    return _read


# --- Happy path ------------------------------------------------------


def test_clean_tick_writes_nothing(fake_home, journal_after, monkeypatch):
    calls = []

    def fake_run(_mk, *args):
        calls.append(args)
        return _cp(_clean_payload(), 0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 0
    assert journal_after() == ""
    # Only one call: the initial verify. No heal, no re-verify.
    assert len(calls) == 1
    assert calls[0] == ("infect", "--verify", "--json")


def test_drift_triggers_heal_and_journal(fake_home, journal_after, monkeypatch):
    sequence = [
        _cp(_dirty_payload({"cursor": ["mcp-stale-command"]}), 1),  # verify-dirty
        _cp("infected 7 targets\n", 0),                              # global-heal
        _cp(_clean_payload(), 0),                                    # post-verify clean
    ]

    def fake_run(_mk, *_args):
        return sequence.pop(0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 0

    entry = journal_after()
    assert "[[Makakoo Watchdog]] caught infect drift" in entry
    assert "cursor (mcp-stale-command)" in entry
    assert "Post-heal verify: clean" in entry


def test_heal_retry_absorbs_transient_failure(fake_home, journal_after, monkeypatch):
    sequence = [
        _cp(_dirty_payload({"vibe": ["memory-symlink-broken"]}), 1),  # initial dirty
        _cp("infected\n", 0),                                          # heal
        _cp(_dirty_payload({"vibe": ["memory-symlink-broken"]}), 1),  # post-verify still dirty (flake)
        _cp(_clean_payload(), 0),                                      # retry clean
    ]

    def fake_run(_mk, *_args):
        return sequence.pop(0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 0, "retry should have confirmed heal"
    assert "Post-heal verify: clean" in journal_after()


def test_heal_fails_nonzero_when_still_dirty(fake_home, journal_after, monkeypatch):
    dirty = _cp(_dirty_payload({"cursor": ["mcp-stale-command"]}), 1)
    sequence = [
        dirty,                # initial verify
        _cp("tried\n", 0),    # global-heal
        dirty,                # post-verify still dirty
        dirty,                # retry still dirty
    ]

    def fake_run(_mk, *_args):
        return sequence.pop(0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 1, "still-dirty after heal+retry should exit 1"
    assert "Post-heal verify: STILL DIRTY" in journal_after()


# --- Escalation + safety ---------------------------------------------


def test_max_repairs_triggers_critical_flag(fake_home, journal_after, monkeypatch):
    # 4 distinct drift issues across two targets (> MAX_DRIFT_FOR_CRITICAL=3)
    sequence = [
        _cp(_dirty_payload({
            "cursor": ["mcp-stale-command", "mcp-stale-env"],
            "vibe": ["memory-symlink-broken", "recursive-symlink-in-memory"],
        }), 1),
        _cp("heal\n", 0),
        _cp(_clean_payload(), 0),
    ]

    def fake_run(_mk, *_args):
        return sequence.pop(0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 0
    entry = journal_after()
    assert "⚠️ critical drift conflict" in entry


def test_json_parse_error_fails_loud(fake_home, journal_after, monkeypatch):
    def fake_run(_mk, *_args):
        return _cp("this is not json", 0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 2
    assert "parse error" in journal_after()


def test_stale_binary_audit_fails_cleanly(fake_home, journal_after, monkeypatch):
    # Regression: dogfood 2026-04-18 hit a stale makakoo on PATH that
    # rejected `--json`, wrote to stderr, exited 2. Empty stdout + bad
    # exit must report "audit failed / exit N" — not the misleading
    # "parse error" which implies the flag is broken, not missing.
    def fake_run(_mk, *_args):
        return _cp(
            stdout="",
            stderr="error: unexpected argument '--json' found\n",
            returncode=2,
        )

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 2
    entry = journal_after()
    assert "audit failed" in entry
    assert "exit 2" in entry
    assert "--json" in entry
    assert "parse error" not in entry


def test_makakoo_binary_missing_fails_loud(fake_home, journal_after, monkeypatch):
    monkeypatch.setattr(watchdog, "resolve_makakoo", lambda: None)
    # `main` is the layer that calls resolve_makakoo — invoke it directly.
    # argparse.parse_args() reads sys.argv, so clear it.
    monkeypatch.setattr(sys, "argv", ["watchdog.py"])
    code = watchdog.main()
    assert code == 2
    assert "binary not found" in journal_after()


# --- Supporting unit tests -------------------------------------------


def test_summarise_drift_counts_issues_and_targets():
    payload = json.loads(_dirty_payload({
        "cursor": ["mcp-stale-command"],
        "vibe": ["memory-symlink-broken", "recursive-symlink-in-memory"],
        "claude": [],
    }))
    count, desc = watchdog.summarise_drift(payload)
    assert count == 3  # 1 + 2
    assert len(desc) == 2  # claude is clean, not in desc
    assert "cursor (mcp-stale-command)" in desc
    assert any("vibe" in d and "memory-symlink-broken" in d for d in desc)


# --- CW-4.1: Durable memory revocations ------------------------------


def _sample_ledger_entry(host: str, home: Path) -> dict:
    return {
        "host": host,
        "resolvedRealPath": str(home / f".{host}" / f"{host.upper()}.md"),
        "blockId": "block:makakoo:infect-memory",
        "createdFile": False,
        "preWriteFileSha256": "a" * 64,
        "postWriteFileSha256": "b" * 64,
        "entryBytes": "<!-- makakoo:infect-memory START v1 -->\nbody\n<!-- makakoo:infect-memory END -->",
        "entrySha256": "c" * 64,
        "separatorBeforeBytes": "\n",
        "separatorAfterBytes": "\n",
        "editKind": "markdown-block",
        "createdInstructionsKey": False,
        "anchorBeforeEmpty": False,
        "entryStartOffset": 10,
        "prefixSha256": "d" * 64,
        "suffixSha256": "e" * 64,
        "prefixLineDigests": [],
        "opencodeElemIndex": None,
        "prefixKeyDigests": [],
        "writerVersion": "1",
        "writtenAt": "2026-12-02T12:00:00Z",
        "state": "owned",
    }


def _write_revocations(
    home: Path,
    hosts: list[str],
    schema_version: object = 1,
    entries: list[dict] | None = None,
    pending_ops: list[dict] | None = None,
) -> Path:
    state_dir = home / ".local" / "state" / "makakoo"
    state_dir.mkdir(parents=True, exist_ok=True)
    path = state_dir / "memory-infect.json"
    payload = {
        "schemaVersion": schema_version,
        "revocations": {
            h: {"revokedAt": "2026-12-02T12:00:00Z", "reason": "uninfect-memory-only"}
            for h in hosts
        },
        "entries": entries if entries is not None else [],
        "pendingOps": pending_ops if pending_ops is not None else [],
    }
    path.write_text(json.dumps(payload), encoding="utf-8")
    return path


def _sample_pending_op(host: str, home: Path) -> dict:
    return {
        "opId": "op-1234-1",
        "host": host,
        "resolvedRealPath": str(home / f".{host}" / f"{host.upper()}.md"),
        "blockId": "block:makakoo:infect-memory",
        "action": "install",
        "preWriteFileSha256": None,
        "targetPostWriteFileSha256": "b" * 64,
        "entrySha256": "c" * 64,
        "tmpPath": None,
        "startedAt": "2026-12-02T12:00:00Z",
        "pendingEntry": None,
    }


def _install_global_bootstrap(makakoo_dir: Path | None = None) -> None:
    mh = makakoo_dir if makakoo_dir is not None else watchdog.makakoo_home()
    global_bs = mh / "bootstrap" / "global.md"
    global_bs.parent.mkdir(parents=True, exist_ok=True)
    global_bs.write_text("# Global bootstrap\n", encoding="utf-8")


def test_revoked_host_memory_drift_is_ignored_without_healing(fake_home, journal_after, monkeypatch):
    _install_global_bootstrap()
    _write_revocations(fake_home, ["codex"])
    calls = []

    def fake_run(_mk, *args):
        calls.append(args)
        return _cp(
            _dirty_payload({
                "codex": ["bootstrap-missing", "memory-symlink-broken"],
                "claude": [],
            }),
            1,
        )

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 0
    assert journal_after() == ""
    assert calls == [("infect", "--verify", "--json")], (
        "watchdog must not run infect --global when only a revoked host has memory drift"
    )


def test_revoked_host_persists_across_relaunch_while_other_hosts_still_heal(
    fake_home, journal_after, monkeypatch
):
    _write_revocations(fake_home, ["codex"])
    calls = []
    sequence = [
        _cp(
            _dirty_payload({
                "codex": ["bootstrap-missing"],
                "claude": ["bootstrap-stale"],
            }),
            1,
        ),
        _cp("healed claude\n", 0),
        _cp(
            _dirty_payload({
                "codex": ["bootstrap-missing"],
                "claude": [],
            }),
            1,
        ),
    ]

    def fake_run(_mk, *args):
        calls.append(args)
        return sequence.pop(0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)

    # First tick heals claude's drifted existing global block via targeted heal
    # while ignoring codex's revoked memory drift.
    code1 = watchdog.tick("/fake/makakoo")
    assert code1 == 0
    assert calls[1] == ("infect", "--global", "--target", "claude")
    entry = journal_after()
    assert "claude (bootstrap-stale)" in entry
    assert "codex" not in entry
    assert "Post-heal verify: clean" in entry

    # Simulated relaunch: fresh tick re-reads state from disk; codex still skipped.
    calls.clear()
    monkeypatch.setattr(
        watchdog,
        "run_makakoo",
        lambda _mk, *args: (
            calls.append(args)
            or _cp(_dirty_payload({"codex": ["bootstrap-missing"], "claude": []}), 1)
        ),
    )
    code2 = watchdog.tick("/fake/makakoo")
    assert code2 == 0
    assert calls == [("infect", "--verify", "--json")]


def test_corrupt_or_unknown_revocation_state_fails_closed(fake_home, journal_after, monkeypatch):
    _write_revocations(fake_home, ["codex"], schema_version=99)
    calls = []

    def fake_run(_mk, *args):
        calls.append(args)
        return _cp(_clean_payload(), 0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 2
    assert calls == [], "watchdog must fail closed and never invoke makakoo on unknown state schema"
    assert "revocation state error" in journal_after()


@pytest.mark.parametrize(
    "bad_payload",
    [
        # Codex P1 #5 minimal cases:
        {"schemaVersion": 1},
        {"schemaVersion": True, "entries": "bad"},
        {"schemaVersion": True, "revocations": {}, "entries": [], "pendingOps": []},
        {"schemaVersion": 1, "revocations": {}, "entries": "bad", "pendingOps": []},
        {"schemaVersion": 1, "revocations": {"codex": "bad"}, "entries": [], "pendingOps": []},
        {"schemaVersion": 1, "revocations": {}, "entries": [{"host": "claude"}], "pendingOps": []},
    ],
)
def test_strict_v1_state_rejects_incomplete_bool_and_mistyped_payloads(
    fake_home, journal_after, monkeypatch, bad_payload
):
    state_dir = fake_home / ".local" / "state" / "makakoo"
    state_dir.mkdir(parents=True, exist_ok=True)
    (state_dir / "memory-infect.json").write_text(json.dumps(bad_payload), encoding="utf-8")
    calls = []
    monkeypatch.setattr(watchdog, "run_makakoo", lambda _mk, *a: calls.append(a) or _cp(_clean_payload(), 0))
    code = watchdog.tick("/fake/makakoo")
    assert code == 2, f"expected fail-closed exit 2 for {bad_payload!r}"
    assert calls == [], f"must not invoke makakoo for invalid state {bad_payload!r}"
    assert "revocation state error" in journal_after()


def test_watchdog_state_is_home_scoped_and_survives_makakoo_home_change(
    fake_home, tmp_path, monkeypatch
):
    _write_revocations(fake_home, ["codex"])
    # Switch MAKAKOO_HOME to an unrelated directory; HOME stays unchanged.
    mh2 = tmp_path / "makakoo-other"
    mh2.mkdir()
    _install_global_bootstrap(mh2)
    monkeypatch.setenv("MAKAKOO_HOME", str(mh2))
    monkeypatch.setenv("HARVEY_HOME", str(mh2))

    calls = []
    monkeypatch.setattr(
        watchdog,
        "run_makakoo",
        lambda _mk, *a: calls.append(a) or _cp(_dirty_payload({"codex": ["bootstrap-missing"]}), 1),
    )
    code = watchdog.tick("/fake/makakoo")
    assert code == 0
    assert calls == [("infect", "--verify", "--json")]


def test_watchdog_heals_authorized_memory_only_host_via_scoped_repair_not_global(
    fake_home, journal_after, monkeypatch
):
    # Triage #2: authorized memory-only host healed strictly via repair-only
    # (`infect --memory-only --repair --host X`), NEVER via `infect --memory-only --host X`
    # and NEVER via `infect --global`.
    _write_revocations(
        fake_home,
        hosts=["codex"],
        entries=[_sample_ledger_entry("claude", fake_home)],
    )
    calls = []
    mem_verify_missing = json.dumps({
        "schemaVersion": 1,
        "mode": "memory-only",
        "clean": False,
        "hosts": [{"host": "claude", "status": "missing", "upToDate": False}],
    })
    mem_verify_clean = json.dumps({
        "schemaVersion": 1,
        "mode": "memory-only",
        "clean": True,
        "hosts": [{"host": "claude", "status": "configured", "upToDate": True}],
    })
    sequence = [
        _cp(mem_verify_missing, 1),    # memory-only verify
        _cp("claude updated\n", 0),    # consent-checked repair-only!
        _cp(mem_verify_clean, 0),      # post-repair memory-only verify
        _cp(_dirty_payload({"codex": ["bootstrap-missing"], "gemini": ["bootstrap-missing"]}), 1),
    ]

    def fake_run(_mk, *args):
        calls.append(args)
        return sequence.pop(0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 0
    assert calls == [
        ("infect", "--memory-only", "--verify", "--json", "--host", "claude"),
        ("infect", "--memory-only", "--repair", "--host", "claude"),
        ("infect", "--memory-only", "--verify", "--json", "--host", "claude"),
        ("infect", "--verify", "--json"),
    ]
    assert not any("--global" in c for c in calls), f"must not run infect --global: {calls}"
    assert "scoped repair `makakoo infect --memory-only --repair --host claude`" in journal_after()


def test_watchdog_does_not_overwrite_damaged_memory_only_conflict(
    fake_home, journal_after, monkeypatch
):
    _write_revocations(
        fake_home,
        hosts=[],
        entries=[_sample_ledger_entry("claude", fake_home)],
    )
    calls = []
    mem_verify_conflict = json.dumps({
        "schemaVersion": 1,
        "mode": "memory-only",
        "clean": False,
        "hosts": [{"host": "claude", "status": "conflict", "upToDate": False}],
    })
    sequence = [
        _cp(mem_verify_conflict, 1),
        _cp(_dirty_payload({"gemini": ["bootstrap-missing"]}), 1),
    ]

    def fake_run(_mk, *args):
        calls.append(args)
        return sequence.pop(0)

    monkeypatch.setattr(watchdog, "run_makakoo", fake_run)
    code = watchdog.tick("/fake/makakoo")
    assert code == 1
    assert not any("--global" in c for c in calls)
    assert not any("--repair" in c for c in calls)
    assert calls == [
        ("infect", "--memory-only", "--verify", "--json", "--host", "claude"),
        ("infect", "--verify", "--json"),
    ]
    assert "memory-only conflicts (not overwritten): claude (conflict)" in journal_after()


def test_watchdog_hybrid_install_targets_only_global_hosts_without_clobbering_scoped(
    fake_home, journal_after, monkeypatch
):
    # Hybrid install: cursor has an existing global block with drifted MCP,
    # claude is memory-only managed, codex is revoked, gemini was never globally infected.
    _write_revocations(
        fake_home,
        hosts=["codex"],
        entries=[_sample_ledger_entry("claude", fake_home)],
    )
    calls = []
    mem_verify_clean = json.dumps({
        "schemaVersion": 1,
        "mode": "memory-only",
        "clean": True,
        "hosts": [{"host": "claude", "status": "configured", "upToDate": True}],
    })
    sequence = [
        _cp(mem_verify_clean, 0),
        _cp(
            _dirty_payload({
                "codex": ["bootstrap-missing"],
                "claude": [],
                "gemini": ["bootstrap-missing", "mcp-missing"],
                "cursor": ["mcp-stale-command"],
            }),
            1,
        ),
        _cp("healed cursor\n", 0),
        _cp(
            _dirty_payload({
                "codex": ["bootstrap-missing"],
                "claude": [],
                "gemini": ["bootstrap-missing", "mcp-missing"],
                "cursor": [],
            }),
            1,
        ),
    ]

    monkeypatch.setattr(watchdog, "run_makakoo", lambda _mk, *a: calls.append(a) or sequence.pop(0))
    code = watchdog.tick("/fake/makakoo")
    assert code == 0
    assert calls[0] == ("infect", "--memory-only", "--verify", "--json", "--host", "claude")
    assert calls[2] == ("infect", "--global", "--target", "cursor")
    assert "cursor (mcp-stale-command)" in journal_after()


def test_memory_only_user_with_all_hosts_revoked_never_triggers_global_infect(
    fake_home, journal_after, monkeypatch
):
    # Triage #3 (Codex P1-3): even if a leftover `bootstrap/global.md` exists on
    # disk, revoking the last scoped host MUST NOT permit `infect --global` to
    # touch never-infected hosts reporting `bootstrap-missing`.
    _install_global_bootstrap()
    _write_revocations(fake_home, ["codex"], entries=[])
    calls = []
    monkeypatch.setattr(
        watchdog,
        "run_makakoo",
        lambda _mk, *a: calls.append(a)
        or _cp(
            _dirty_payload({
                "codex": ["bootstrap-missing"],
                "claude": ["bootstrap-missing", "mcp-missing"],
                "gemini": ["bootstrap-missing"],
            }),
            1,
        ),
    )
    code = watchdog.tick("/fake/makakoo")
    assert code == 0
    assert calls == [("infect", "--verify", "--json")], (
        f"must only run read-only verify and never invoke infect --global: {calls}"
    )
    assert journal_after() == ""


def test_unresolved_pending_op_blocks_global_audit_and_heal(
    fake_home, journal_after, monkeypatch
):
    # Triage #3 (Codex P1-3): an interrupted first memory-only install with only
    # an unresolved pendingOp (empty entries + empty revocations) MUST NEVER
    # fall through to global audit/heal, even when bootstrap/global.md exists.
    _install_global_bootstrap()
    _write_revocations(
        fake_home,
        hosts=[],
        entries=[],
        pending_ops=[_sample_pending_op("claude", fake_home)],
    )
    calls = []
    monkeypatch.setattr(
        watchdog,
        "run_makakoo",
        lambda _mk, *a: calls.append(a) or _cp(_dirty_payload({"cursor": ["bootstrap-stale"]}), 1),
    )
    code = watchdog.tick("/fake/makakoo")
    assert code == 1
    assert calls == [], f"must not invoke global audit/heal while pendingOp is unresolved: {calls}"
    assert "unresolved memory-only pending operation" in journal_after()


def test_global_repair_refreshes_stale_existing_block_only_without_adding_absent_hosts(
    fake_home, journal_after, monkeypatch
):
    # Triage #3: global repair refreshes hosts with an existing drifted global
    # block (`bootstrap-stale`) via explicit `--target`, never adding absent hosts
    # (`bootstrap-missing`) or touching revoked hosts.
    _write_revocations(fake_home, hosts=["gemini"], entries=[])
    calls = []
    sequence = [
        _cp(
            _dirty_payload({
                "cursor": ["bootstrap-stale"],
                "claude": ["bootstrap-missing", "mcp-missing"],
                "gemini": ["bootstrap-stale"],
            }),
            1,
        ),
        _cp("healed cursor\n", 0),
        _cp(
            _dirty_payload({
                "cursor": [],
                "claude": ["bootstrap-missing", "mcp-missing"],
                "gemini": ["bootstrap-stale"],
            }),
            1,
        ),
    ]
    monkeypatch.setattr(watchdog, "run_makakoo", lambda _mk, *a: calls.append(a) or sequence.pop(0))
    code = watchdog.tick("/fake/makakoo")
    assert code == 0
    assert calls == [
        ("infect", "--verify", "--json"),
        ("infect", "--global", "--target", "cursor"),
        ("infect", "--verify", "--json"),
    ]
    assert "cursor (bootstrap-stale)" in journal_after()


def test_watchdog_repairs_stale_memory_only_host_and_skips_unsupported_codex(
    fake_home, journal_after, monkeypatch
):
    # Triage #2 + #6 (D15) + #7: stale (`upToDate: false`) authorized host uses
    # `--memory-only --repair`, while `unsupported` codex is never repaired.
    _write_revocations(
        fake_home,
        hosts=[],
        entries=[
            _sample_ledger_entry("claude", fake_home),
            _sample_ledger_entry("codex", fake_home),
        ],
    )
    calls = []
    mem_verify_stale = json.dumps({
        "schemaVersion": 1,
        "mode": "memory-only",
        "clean": False,
        "hosts": [
            {"host": "claude", "status": "configured", "upToDate": False},
            {"host": "codex", "status": "unsupported", "upToDate": False},
        ],
    })
    mem_verify_post = json.dumps({
        "schemaVersion": 1,
        "mode": "memory-only",
        "clean": False,
        "hosts": [
            {"host": "claude", "status": "configured", "upToDate": True},
            {"host": "codex", "status": "unsupported", "upToDate": False},
        ],
    })
    sequence = [
        _cp(mem_verify_stale, 1),
        _cp("claude updated\n", 0),
        _cp(mem_verify_post, 1),
        _cp(_dirty_payload({"gemini": ["bootstrap-missing"]}), 1),
    ]
    monkeypatch.setattr(watchdog, "run_makakoo", lambda _mk, *a: calls.append(a) or sequence.pop(0))
    code = watchdog.tick("/fake/makakoo")
    assert code == 0
    assert calls == [
        ("infect", "--memory-only", "--verify", "--json", "--host", "claude", "--host", "codex"),
        ("infect", "--memory-only", "--repair", "--host", "claude"),
        ("infect", "--memory-only", "--verify", "--json", "--host", "claude", "--host", "codex"),
        ("infect", "--verify", "--json"),
    ]
    assert "scoped repair `makakoo infect --memory-only --repair --host claude`" in journal_after()
