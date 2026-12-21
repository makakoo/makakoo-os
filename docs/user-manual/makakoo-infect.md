# `makakoo infect` — CLI reference

`makakoo infect` writes the Makakoo bootstrap block into every AI CLI host's
global instructions file — `~/.claude/CLAUDE.md` for Claude Code,
`~/.gemini/GEMINI.md` for Gemini CLI, and equivalents for OpenCode, Codex,
Vibe, Qwen, Cursor, pi, and Kimi. It also registers the `harvey` MCP server in each
CLI's MCP config. Once infected, any of those CLIs loads the Harvey persona
and has access to all Makakoo tools automatically.

Infect is idempotent: it diffs the current block against the shipped
version and only writes when the content has changed. It never touches your
shell dotfiles.

## Flag reference

| Flag | Meaning |
|---|---|
| *(none)* | Write bootstrap block + MCP registration to all detected CLIs. |
| `--memory-only --host <id>` | Share memory with the named CLI only, without persona, MCP, or hook changes. Repeat `--host` or use a comma-separated list. |
| `--global` | Explicit form of the default mode. |
| `--mcp` | Write only the MCP server registration; skip the bootstrap markdown. |
| `--verify` | Audit without writing. Exit code 1 when any drift is detected (CI-safe). |
| `--json` | Emit the drift report as structured JSON (only with `--verify`). |
| `--deep` | Extend `--verify` to also audit per-project entries, workspace `.mcp.json` files, and stale worktree records. |
| `--repair` | With `--verify --deep`: apply canonical rewrites to every zombie entry found. |
| `--dry-run` | Preview what would be written without touching any files. |
| `--target <list>` | Restrict global infect to a comma-separated subset: `claude,gemini,codex,opencode,vibe,qwen,cursor,pi,kimi`. With `--local`, only project-derivative targets apply: `claude,gemini,codex,opencode,vibe,qwen,cursor`. |
| `--local` | Project-scoped infect: write `.harvey/context.md` + per-CLI derivatives in the nearest project root. |
| `--dir <path>` | Target directory for `--local` (defaults to cwd, walks up to find `.git/`). |
| `--detect-installed-only` | With `--local`: only write derivatives for CLIs that have a `~/.<cli>/` dotdir. |
| `--ignore-derivatives` | With `--local`: upsert a `.gitignore` block listing the six derivative paths. |

## Share memory without installing the full bootstrap

Preview the selected slots, install the memory pointers, and verify again:

```sh
makakoo infect --memory-only --host codex,kimi --verify --json
makakoo infect --memory-only --host codex,kimi
makakoo infect --memory-only --host codex,kimi --verify --json
```

| Host ID | Memory slot |
|---|---|
| `claude` | `$CLAUDE_CONFIG_DIR/CLAUDE.md` or `~/.claude/CLAUDE.md` |
| `gemini` | `~/.gemini/GEMINI.md` |
| `codex` | `$CODEX_HOME/AGENTS.md` or `~/.codex/AGENTS.md` |
| `opencode` | `$OPENCODE_CONFIG`, `$OPENCODE_HOME/opencode.json`, `$XDG_CONFIG_HOME/opencode/opencode.json`, or `~/.config/opencode/opencode.json`, in that order |
| `vibe` | `~/.vibe/instructions.md` |
| `cursor` | `~/.cursor/rules.md` |
| `qwen` | `~/.qwen/QWEN.md` |
| `pi` | `~/.pi/AGENTS.md` |
| `kimi` | `~/.kimi/agents/makakoo/agent.yaml`, inside `agent.system_prompt_args.ROLE_ADDITIONAL` |
| Any registered custom ID | The Markdown bootstrap file registered with `makakoo cli add <name>` in `$MAKAKOO_HOME/config/cli_hosts.json`. Use `makakoo cli list` to see these registrations. |

The host configuration directory must already exist. For Kimi, Makakoo can create
its own agent under an existing `~/.kimi`. Codex memory-only mode does not modify
`~/AGENTS.md` or `config.toml`. Markdown slots, including Kimi's role, use
`block:makakoo:infect-memory`. OpenCode uses an `instructions` entry pointing to
`$MAKAKOO_HOME/bootstrap/memory-instructions.md`.

`--verify --json` is read-only. The response has `schemaVersion`, `mode`, `clean`,
and `hosts`. Each requested host appears once, in request order, with these keys:
`host` (a built-in or custom ID), `status`, `slotPath`, `format` (`markdown` or
`opencode-json`), `entry`, `instructionFile`, `upToDate`, `memoryPaths`,
`installedMemoryPaths`, `persistsAfterDisconnect`, `legacyBlockPresent`,
`residualWiring`, and `reason`. Verification exits 0 if all pointers are current
and 1 otherwise. Unknown IDs reject the entire request with exit 2 before any
writes. Use [memory-only uninfect](makakoo-uninfect.md) to disconnect.

## Key use patterns

### Initial infect after install

```sh
# preview what would be written
makakoo infect --dry-run

# apply to all detected CLIs
makakoo infect

# restrict to two CLIs only
makakoo infect --target claude,gemini
```

### CI drift check

```sh
# exits 0 when all CLIs are in sync, exits 1 when any drift detected
makakoo infect --verify

# machine-readable form for scripting
makakoo infect --verify --json | jq '.drifted[]'
```

### Project-local infect (adds Harvey context to one repo)

```sh
cd ~/projects/my-app
makakoo infect --local
# writes .harvey/context.md + CLAUDE.md, GEMINI.md, AGENTS.md, etc.
# use --ignore-derivatives to gitignore the derivatives automatically
makakoo infect --local --ignore-derivatives
```

## Related commands

- [`makakoo-uninfect.md`](makakoo-uninfect.md) — symmetric remove operation
- [`makakoo-mcp.md`](makakoo-mcp.md) — the MCP server that infect registers
- [`setup-wizard.md`](setup-wizard.md) — the `infect` section of the setup wizard calls this

## Common gotcha

**`makakoo infect --verify` reports drift on every run even after a successful `infect`.**
Usually caused by running two different versions of the binary: the installed
CLI version and the build in `target/debug/`. The bootstrap block content
differs between versions, so the newer binary always sees the older block as
stale. Fix: `cargo install makakoo` to get a single consistent binary on
`$PATH`, then re-run `makakoo infect` once to stamp the current version.
