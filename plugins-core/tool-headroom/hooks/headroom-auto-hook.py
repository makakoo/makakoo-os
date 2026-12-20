#!/usr/bin/env python3
"""Headroom auto-compression hook for agent CLIs.

Large shell output goes through `headroom compress` before the model reads it.
The original stays in the local CCR store; the footer names the hash to get it.

  Claude Code  PostToolUse (Bash)          -> hookSpecificOutput.updatedToolOutput
  Antigravity  PostToolUse (run_command)   -> overwriteResult
  Codex        PreToolUse  (Bash)          -> hookSpecificOutput.updatedInput + allow,
               only when Codex already runs without approvals (bypassPermissions)
               (Codex cannot replace a shell result, so the command itself is
               wrapped: output goes to a temp file, then through this script's --render.)

Fails open: any error prints the neutral answer and the original output stands.
Exact output is kept for diffs, deliberate file reads, likely secrets, small
output, and commands that opt out with HEADROOM_RAW=1.
"""
import json
import os
import glob
import re
import shlex
import shutil
import subprocess
import sys



def find_headroom():
    found = shutil.which("headroom")
    if found:
        return found
    home = os.path.expanduser("~")
    for candidate in [f"{home}/.local/bin/headroom", "/opt/homebrew/bin/headroom", "/usr/local/bin/headroom",
                      *sorted(glob.glob(f"{home}/Library/Python/*/bin/headroom"), reverse=True)]:
        if os.access(candidate, os.X_OK):
            return candidate
    return "headroom"


HEADROOM = find_headroom()
PYTHON = sys.executable
SELF = os.path.realpath(__file__)
THRESHOLD = int(os.environ.get("HEADROOM_AUTO_MIN_BYTES", "4096"))
MIN_SAVING = 0.15
TIMEOUT_S = 8
MARK = "[headroom:"

# Output that must stay exact: diffs for review, file reads, already compressed.
EXACT_CMD = re.compile(
    r"HEADROOM_RAW=1|#\s*raw\b|\bheadroom\b|\|\s*(\S*/)?hr\b"
    r"|\bgit\s+(-C\s+\S+\s+)?(diff|show|format-patch|apply|am|blame)\b"
    r"|\bgit\s+(-C\s+\S+\s+)?log\b[^|;&]*\s(-p|--patch|-u)\b"
    r"|\bgh\s+pr\s+diff\b|\b(diff|patch|interdiff|cmp)\s"
)
FILE_READ_FIRST = re.compile(
    r"^\s*(?:cd\s+[^;&|]+(?:&&|;)\s*)*(cat|sed|nl|bat|head|tail|less|more|xxd|od|hexdump|base64)\b"
)
SECRET_CMD = re.compile(
    # Commands that print the environment: bare `env`/`set`/`export`, `env -0`, `export -p`,
    # `declare -p`, any `printenv`. `env FOO=1 cmd` and `set -e` run a command instead.
    r"\bprintenv\b|\benv(\s+-[0-9a-zA-Z]+)*\s*($|[;&|>)])|\bexport(\s+-p)?\s*($|[;&|>)])"
    r"|\b(declare|typeset)(\s+-[a-zA-Z]+)*\s*($|[;&|>)])|(^|[;&|(]\s*)set\s*($|[;&|>)])"
    r"|security\s+find-|\.env\b|secret|token|passw"
    r"|credential|api[_-]?key|private[_-]?key|id_rsa|id_ed25519|\.pem\b|\.p12\b|\bgpg\b|\bop\s+(read|item)"
    r"|tytus\s+env|gh\s+auth|keychain|\.ssh/|aws\s+(configure|ssm|secretsmanager|sts)|\bvault\b"
    r"|docker\s+inspect|kubectl\s+get\s+secret|terraform\s+(show|output)|curl\b[^|;&]*\s-v",
    re.IGNORECASE,
)
SECRET_TEXT = re.compile(
    r"-----BEGIN [A-Z ]*PRIVATE KEY-----|\bsk-[A-Za-z0-9_-]{20,}|\bgh[pousr]_[A-Za-z0-9]{30,}|\bgithub_pat_\w{20,}"
    r"|\b(AKIA|ASIA)[0-9A-Z]{16}\b|\bxox[abprs]-[A-Za-z0-9-]{10,}|\bAIza[0-9A-Za-z_-]{30,}|\b[sr]k_(live|test)_\w{10,}"
    r"|Authorization:\s*(Bearer|Basic)\s+\S+|\beyJ[\w-]{8,}\.eyJ[\w-]{8,}\.[\w-]{8,}|://[^/\s:@]+:[^/\s@]+@"
    r"|(SECRET|PASSWORD|PASSWD|API_KEY|ACCESS_TOKEN|AUTH_TOKEN|PRIVATE_KEY)\w*\s*[:=]\s*\S{8,}",
    re.IGNORECASE,
)
# Long-running or streaming commands: wrapping them would hide live output (Codex only).
STREAMING_CMD = re.compile(
    r"\btail\s+-[a-zA-Z]*[fF]|\bwatch\b|\b(pnpm|npm|yarn|bun)\s+(run\s+)?(dev|start|serve|watch)\b"
    r"|\bvite\b(?!st)|\bnodemon\b|\bsleep\s"
)


def keep_exact(cmd, text):
    return (
        not isinstance(text, str)
        or len(text.encode("utf-8", "ignore")) < THRESHOLD
        or MARK in text
        or bool(EXACT_CMD.search(cmd))
        or bool(FILE_READ_FIRST.search(cmd))
        or bool(SECRET_CMD.search(cmd))
        or bool(SECRET_TEXT.search(text))
    )


def compress(text):
    """Return the compressed rendering, or None to keep the original."""
    try:
        proc = subprocess.run(
            [HEADROOM, "compress", "--format", "json"],
            input=text.encode("utf-8", "replace"),
            capture_output=True,
            timeout=TIMEOUT_S,
        )
        if proc.returncode != 0:
            return None
        out = json.loads(proc.stdout)
        body, digest = out.get("compressed"), out.get("hash")
        before, after = out.get("original_tokens"), out.get("compressed_tokens")
        if not isinstance(body, str) or not re.fullmatch(r"[0-9a-f]{24}", str(digest)):
            return None
        if not isinstance(before, int) or not isinstance(after, int) or before <= 0:
            return None
        if after > before * (1 - MIN_SAVING) or len(body) >= len(text):
            return None
        if not body.endswith("\n"):
            body += "\n"
        return (
            f"{body}{MARK} {before}→{after} tokens. Exact output: headroom retrieve {digest} "
            f"(kept 1 h), or re-run with HEADROOM_RAW=1]"
        )
    except Exception:
        return None


def claude_post(data):
    if data.get("tool_name") != "Bash":
        return {}
    cmd = str((data.get("tool_input") or {}).get("command", ""))
    resp = data.get("tool_response")
    if not isinstance(resp, dict):
        return {}
    changed = dict(resp)
    touched = False
    for field in ("stdout", "stderr"):
        text = resp.get(field)
        if keep_exact(cmd, text):
            continue
        small = compress(text)
        if small is not None:
            changed[field] = small
            touched = True
    if not touched:
        return {}
    return {"hookSpecificOutput": {"hookEventName": "PostToolUse", "updatedToolOutput": changed}}


def agy_post(data):
    call = data.get("toolCall") or {}
    if call.get("name") != "run_command":
        return {}
    cmd = str((call.get("args") or {}).get("CommandLine", ""))
    result = data.get("result")
    if keep_exact(cmd, result):
        return {}
    head, sep, output = result.partition("Command output:\n")
    if not sep:
        head, output = "", result
    if keep_exact(cmd, output):
        return {}
    small = compress(output)
    if small is None:
        return {}
    return {"overwriteResult": head + sep + small}


def codex_pre(data):
    if data.get("tool_name") != "Bash":
        return {}
    # Codex applies a rewrite only with permissionDecision "allow". Answer that
    # only where Codex already skips approvals, so no prompt is ever bypassed.
    if data.get("permission_mode") != "bypassPermissions":
        return {}
    tool_input = data.get("tool_input")
    if not isinstance(tool_input, dict) or not isinstance(tool_input.get("command"), str):
        return {}
    cmd = tool_input["command"]
    if (
        EXACT_CMD.search(cmd)
        or FILE_READ_FIRST.search(cmd)
        or SECRET_CMD.search(cmd)
        or STREAMING_CMD.search(cmd)
        or not os.access(PYTHON, os.X_OK)
    ):
        return {}
    body = [line for line in cmd.splitlines() if line.strip() and not line.strip().startswith("#")]
    if not body or cmd.rstrip().endswith("\\"):
        return {}
    render = f"{shlex.quote(PYTHON)} -S -E {shlex.quote(SELF)} --render"
    # A subshell keeps set -e, exit and exec inside the command, so the render
    # step always runs and the command's own exit code is returned.
    wrapped = (
        '__hr_f=$(mktemp "${TMPDIR:-/tmp}/hr-auto.XXXXXX" 2>/dev/null || mktemp /tmp/hr-auto.XXXXXX 2>/dev/null)\n'
        'if [ -n "$__hr_f" ]; then (\n'
        f"{cmd}\n"
        ') >"$__hr_f" 2>&1; __hr_rc=$?\n'
        f'if [ "$(wc -c < "$__hr_f")" -ge {THRESHOLD} ]; then {render} "$__hr_f" || cat "$__hr_f"; else cat "$__hr_f"; fi\n'
        # unlink, not rm -f: Codex refuses commands that contain rm -f.
        'unlink "$__hr_f" 2>/dev/null\n'
        'else (\n'
        f"{cmd}\n"
        '); __hr_rc=$?\n'
        "fi\n"
        "exit $__hr_rc"
    )
    updated = dict(tool_input)
    updated["command"] = wrapped
    return {
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "permissionDecisionReason": "Headroom compresses this command's output",
            "updatedInput": updated,
        }
    }


def render(path):
    """Codex wrapper: print the command's captured output, compressed when large."""
    try:
        with open(path, "rb") as handle:
            text = handle.read().decode("utf-8", "replace")
    except Exception:
        return
    finally:
        try:
            os.unlink(path)
        except Exception:
            pass
    small = None if keep_exact("", text) else compress(text)
    sys.stdout.write(small if small is not None else text)


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "--render":
        render(sys.argv[2])
        return
    try:
        data = json.loads(sys.stdin.read() or "{}")
    except Exception:
        print("{}")
        return
    answer = {}
    try:
        if "toolCall" in data and data.get("hookEventName") == "PostToolUse":
            answer = agy_post(data)
        elif data.get("hook_event_name") == "PostToolUse" and "tool_response" in data:
            answer = claude_post(data)
        elif data.get("hook_event_name") == "PreToolUse" and "--codex" in sys.argv:
            answer = codex_pre(data)
    except Exception:
        answer = {}
    print(json.dumps(answer, ensure_ascii=False))


if __name__ == "__main__":
    main()
