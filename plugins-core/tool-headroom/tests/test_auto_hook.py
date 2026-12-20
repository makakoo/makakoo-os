"""headroom-auto-hook: what gets compressed, what stays exact, and each CLI's answer shape."""
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

HOOKS = Path(__file__).resolve().parents[1] / "hooks"
FRONT = HOOKS / "headroom-auto-hook"
needs_headroom = pytest.mark.skipif(shutil.which("headroom") is None, reason="headroom binary not installed")

# Repetitive build-log text that Headroom shrinks well, with one failure to keep.
LOG = "\n".join(
    [f" ✓ src/module{i}.test.ts (12 tests) {i % 97}ms" for i in range(400)]
    + [" FAIL src/x.test.ts > adds > returns 3", "AssertionError: expected 2 to be 3", " Test Files  1 failed | 400 passed"]
)


def run(payload, *args, env=None):
    proc = subprocess.run(
        [str(FRONT), *args], input=json.dumps(payload), capture_output=True, text=True,
        env={**os.environ, **(env or {})}, timeout=60,
    )
    assert proc.returncode == 0, proc.stderr
    return json.loads(proc.stdout)


def claude(cmd, out):
    return {"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {"command": cmd},
            "tool_response": {"stdout": out, "stderr": "", "interrupted": False, "isImage": False}}


def agy(cmd, out, tool="run_command"):
    return {"hookEventName": "PostToolUse", "toolCall": {"name": tool, "args": {"CommandLine": cmd}},
            "result": "Command exited with code 1.\n\nCommand output:\n" + out}


def codex(cmd, mode="bypassPermissions"):
    return {"hook_event_name": "PreToolUse", "tool_name": "Bash", "permission_mode": mode,
            "tool_input": {"command": cmd}}


@needs_headroom
def test_claude_large_output_is_compressed_with_retrieval_footer():
    answer = run(claude("pnpm vitest run", LOG))["hookSpecificOutput"]
    assert answer["hookEventName"] == "PostToolUse"
    out = answer["updatedToolOutput"]
    assert set(out) == {"stdout", "stderr", "interrupted", "isImage"}
    assert len(out["stdout"]) < len(LOG)
    assert "AssertionError: expected 2 to be 3" in out["stdout"]
    assert "headroom retrieve " in out["stdout"].splitlines()[-1]


@needs_headroom
def test_agy_keeps_exit_line_and_compresses_output():
    out = run(agy("pnpm vitest run", LOG))["overwriteResult"]
    assert out.startswith("Command exited with code 1.\n\nCommand output:\n")
    assert "headroom retrieve " in out


@pytest.mark.parametrize("cmd", [
    "git diff main", "git -C repo show HEAD", "gh pr diff 12", "cd x && cat src/a.ts", "sed -n 1,400p f",
    "printenv", "printenv DATABASE_URL", "env", "env -0", "export -p", "declare -p", "set", "cat .env",
    "security find-generic-password -s x", "aws ssm get-parameter --with-decryption --name x", "vault kv get x",
    "docker inspect web", "HEADROOM_RAW=1 pnpm test", "pnpm test | hr", "headroom compress < f",
])
def test_exact_output_commands_are_left_alone(cmd):
    assert run(claude(cmd, LOG)) == {}
    assert run(agy(cmd, LOG)) == {}


def test_small_output_and_other_tools_are_left_alone():
    assert run(claude("ls", "a\nb\n")) == {}
    assert run(agy("ls", LOG, tool="view_file")) == {}


@pytest.mark.parametrize("secret", [
    "sk-" + "A" * 30, "github_pat_" + "a" * 30, "ASIA" + "B" * 16, "sk_live_" + "c" * 20,
    "Authorization: Bearer abc.def", "eyJhbGciOiJIUzI1.eyJzdWIiOiIxMjM0.SflKxwRJSMeKKF2QT4fw",
    "postgres://app:hunter2hunter2@db/x", "AWS_SECRET_ACCESS_KEY=abcdEFGH1234",
])
def test_output_with_a_secret_is_never_stored(secret):
    assert run(claude("ls", LOG + "\n" + secret + "\n")) == {}


@needs_headroom
@pytest.mark.parametrize("cmd", ["env NODE_ENV=test pnpm vitest run", "set -euo pipefail; pnpm vitest run"])
def test_commands_that_only_set_env_are_still_compressed(cmd):
    assert "hookSpecificOutput" in run(claude(cmd, LOG))


def test_codex_wraps_only_without_approvals():
    answer = run(codex("pnpm vitest run"), "--codex")["hookSpecificOutput"]
    assert answer["permissionDecision"] == "allow"
    wrapped = answer["updatedInput"]["command"]
    assert "(\npnpm vitest run\n)" in wrapped and wrapped.rstrip().endswith("exit $__hr_rc")
    assert "rm -" not in wrapped  # Codex refuses rm -f style commands
    for mode in ("default", "acceptEdits", "plan", None):
        assert run(codex("pnpm vitest run", mode), "--codex") == {}


@pytest.mark.parametrize("cmd", ["tail -f x.log", "pnpm dev", "sleep 30", "", "# just a note", "echo hi \\"])
def test_codex_leaves_streaming_and_unwrappable_commands_alone(cmd):
    assert run(codex(cmd), "--codex") == {}


def wrapped_run(cmd, tmp_path, shell="bash"):
    answer = run(codex(cmd), "--codex")
    script = answer["hookSpecificOutput"]["updatedInput"]["command"]
    return subprocess.run([shell, "-c", script], capture_output=True, text=True, timeout=60,
                          env={**os.environ, "TMPDIR": str(tmp_path)})


@pytest.mark.parametrize("cmd,code,text", [
    ("set -e; echo boom >&2; false; echo never", 1, "boom"),
    ("echo out; exit 3", 3, "out"),
    ("tr a-z A-Z <<'EOF'\nline one\nEOF", 0, "LINE ONE"),
    ("cd / && pwd  # trailing comment", 0, "/"),
])
def test_codex_wrapper_keeps_small_output_and_exit_code(tmp_path, cmd, code, text):
    for shell in ("bash", "zsh") if shutil.which("zsh") else ("bash",):
        proc = wrapped_run(cmd, tmp_path, shell)
        assert proc.returncode == code, (shell, proc.stdout, proc.stderr)
        assert text in proc.stdout and "never" not in proc.stdout
        assert list(tmp_path.iterdir()) == []


def test_codex_wrapper_runs_without_a_writable_tmpdir(tmp_path):
    proc = wrapped_run("echo still here", tmp_path / "missing")
    assert proc.returncode == 0 and "still here" in proc.stdout


@needs_headroom
def test_codex_wrapper_keeps_exit_code_and_compresses(tmp_path):
    answer = run(codex("for i in $(seq 1 400); do echo \" ✓ src/m$i.test.ts (12 tests) 5ms\"; done; false"), "--codex")
    script = answer["hookSpecificOutput"]["updatedInput"]["command"]
    proc = subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=60,
                          env={**os.environ, "TMPDIR": str(tmp_path)})
    assert proc.returncode == 1
    assert "headroom retrieve " in proc.stdout
    assert list(tmp_path.iterdir()) == []  # temp capture file removed


def test_bad_input_fails_open():
    proc = subprocess.run([str(FRONT)], input="x" * 5000, capture_output=True, text=True, timeout=60)
    assert proc.returncode == 0 and json.loads(proc.stdout) == {}
