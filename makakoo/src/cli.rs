//! clap definitions for the `makakoo` CLI.
//!
//! Every subcommand is a variant on [`Commands`]. T17 appends `Daemon`
//! and `Infect` variants — keep this file touchable as a shared edit
//! boundary across waves 5 and 6.

use clap::{Args, Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "makakoo",
    version,
    about = "Makakoo OS — autonomous cognitive extension"
)]
pub struct Cli {
    /// Subcommand. Optional so bare `makakoo` (no args) can land on a
    /// friendly first-run banner instead of clap's "subcommand required"
    /// error. The same Tytus v0.6 Phase A pattern.
    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// Search the Brain with FTS5 (default) or semantic vectors.
#[derive(Parser, Debug)]
pub struct SearchArgs {
    /// Query text (use quotes to group).
    pub query: String,
    /// Maximum hits to return.
    #[arg(short, long, default_value_t = 10)]
    pub limit: usize,
    /// Search by meaning instead of keywords. Build vectors with sync --embed first.
    #[arg(long)]
    pub semantic: bool,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run the MCP stdio server (delegates to the `makakoo-mcp` binary).
    Mcp {
        /// Arguments forwarded verbatim to `makakoo-mcp`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Install, inspect or remove the offline multilingual embedding model.
    Embed {
        #[command(subcommand)]
        cmd: EmbedCmd,
    },

    /// Search the Brain with FTS5 (default) or semantic vectors.
    Search(SearchArgs),

    /// Ask a question using keyword and available vector hits, then synthesize with the LLM.
    Query {
        /// Natural-language question.
        question: String,
        /// Number of retrieved hits to stuff into the LLM context.
        #[arg(long, default_value_t = 5)]
        top_k: usize,
        /// Override the LLM model name.
        #[arg(long, default_value = "ail-compound")]
        model: String,
        /// Print the assembled L0+L1+L2 memory block before the LLM
        /// answer (also accessible as `--show-memory`).
        #[arg(short = 'v', long = "show-memory")]
        show_memory: bool,
    },

    /// SANCHO proactive task engine.
    Sancho {
        #[command(subcommand)]
        cmd: SanchoCmd,
    },

    /// Buddy (active mascot) status.
    Buddy {
        #[command(subcommand)]
        cmd: BuddyCmd,
    },

    /// Nursery mascot registry.
    Nursery {
        #[command(subcommand)]
        cmd: NurseryCmd,
    },

    /// Memory consolidation pass ("dream").
    Dream,

    /// Flag a wrong-response funnel entry — manual GYM Layer 1 producer.
    /// Replaces `harvey flag`.
    Flag {
        /// Free-form reason / what was wrong.
        reason: String,
        /// Skill in scope (best-effort hint to Layer 2).
        #[arg(long)]
        skill: Option<String>,
    },

    /// Sync the on-disk Brain (pages/journals/auto-memory) into FTS5.
    /// Replaces Python `superbrain sync`.
    Sync {
        /// Re-index every file regardless of stored content_hash.
        #[arg(long)]
        force: bool,
        /// Also build meaning search vectors (best effort). Use embed install
        /// for offline embeddings, or configure an embedding gateway.
        #[arg(long)]
        embed: bool,
        /// Skip the auto-memory dir (default: include if present).
        #[arg(long)]
        no_auto_memory: bool,
        /// Maximum docs to embed in this pass when `--embed` is set.
        #[arg(long, default_value_t = 200)]
        embed_limit: usize,
        /// Index a single file under pages/journals instead of a full
        /// walk. Useful as a post-write hook.
        #[arg(long)]
        file: Option<std::path::PathBuf>,
    },

    /// Manage Brain sources and portable Open Knowledge Format bundles.
    Brain {
        #[command(subcommand)]
        cmd: BrainCmd,
    },

    /// Memory subsystem diagnostics and maintenance.
    Memory {
        #[command(subcommand)]
        cmd: MemoryCmd,
    },

    /// Print memory promotion candidates.
    Promotions {
        /// Only include candidates scoring at or above this threshold.
        #[arg(long, default_value_t = 0.70)]
        threshold: f32,
        /// Maximum candidates to print.
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },

    /// Run a Python skill by name.
    Skill {
        /// Skill name (e.g. `canary`, `browse`).
        name: String,
        /// Arguments forwarded to the skill's entry script.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Update Makakoo OS by detecting the install method (cargo /
    /// homebrew / curl-pipe) and running the matching updater. Prints
    /// the version delta and, when the version changed and a daemon is
    /// installed, restarts the daemon automatically (opt out with
    /// `--no-daemon-restart`).
    Update(UpgradeArgs),

    /// Legacy spelling for `makakoo update`.
    Upgrade(UpgradeArgs),

    /// Run a pattern — one-shot LLM dispatch with strategy + mascot
    /// composition. Pattern primitive shipped by
    /// SPRINT-PATTERN-SUBSTRATE-V1. Pattern name resolves with or
    /// without the `pattern-` prefix (e.g. `summarize` or
    /// `pattern-summarize`). Input arrives via `--input`, an
    /// `--input @file` path, or stdin when `--input -` is set.
    Run {
        /// Pattern name. The `pattern-` directory prefix is optional.
        pattern: String,
        /// User input as a literal string, `@/path/to/file` to read from
        /// disk, or `-` to read from stdin. Bound to the canonical
        /// `input` variable. Omit to skip.
        #[arg(short = 'i', long)]
        input: Option<String>,
        /// Set additional variables — `--var name=value`. Repeatable.
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,
        /// Override the mascot persona (e.g. `olibia`).
        #[arg(long)]
        mascot: Option<String>,
        /// Override the strategy (`cot`, `tot`, `react`,
        /// `harvey-rigor`, `caveman`).
        #[arg(long)]
        strategy: Option<String>,
        /// Override the model. Resolution: flag > pattern.toml >
        /// FABRIC_MODEL_<NAME> env > kernel default.
        #[arg(long)]
        model: Option<String>,
        /// Override the vendor. Same precedence sans env.
        #[arg(long)]
        vendor: Option<String>,
        /// Compose without firing — prints route + composed messages
        /// to stdout. No network call. Exits 0.
        #[arg(long)]
        dry_run: bool,
        /// Validate the response is JSON and emit it raw. Non-JSON
        /// responses produce exit code 2 with the body on stderr.
        #[arg(long)]
        json: bool,
        /// Prevent system idle sleep while this pattern run executes
        /// (display may still sleep; opt out globally with MAKAKOO_NO_WAKE_LOCK=1).
        #[arg(long)]
        keep_awake: bool,
    },

    /// Print version, persona, and build metadata.
    Version,

    /// Interactive setup wizard — a re-runnable dispatcher with one
    /// section per configurable area (persona, updates, brain, cli-agent,
    /// terminal, lope, model-provider, infect). Run with no args to walk
    /// every section in order; pass a section name to run just one;
    /// or use `--only` / `--skip` to scope.
    Setup {
        /// Run only this section. If omitted, every section runs in
        /// order. Valid names: `persona`, `updates`, `brain`, `cli-agent`,
        /// `terminal` (macOS only), `lope`, `model-provider`, `infect`.
        section: Option<String>,
        /// Run only the given sections (comma-separated or repeat).
        /// Wins over `--skip` when both are set.
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Skip these sections (comma-separated or repeat).
        #[arg(long, value_delimiter = ',')]
        skip: Vec<String>,
        /// Don't prompt — print current state and exit 0. Also the
        /// default behavior when stdin isn't a TTY.
        #[arg(long)]
        non_interactive: bool,
        /// Wipe `$MAKAKOO_HOME/state/makakoo-setup/completed.json`
        /// before running so every section re-asks.
        #[arg(long)]
        reset: bool,
        /// Re-run the persona section and overwrite an existing
        /// `config/persona.json`. Other sections ignore this flag.
        #[arg(long)]
        force: bool,
    },

    /// Daemon management — install/uninstall/status/restart/logs/run.
    Daemon {
        #[command(subcommand)]
        cmd: crate::daemon::DaemonCmd,
    },

    /// Infect CLI global slots with the Makakoo bootstrap block AND
    /// the harvey MCP server registration.
    Infect {
        /// Write the bootstrap markdown into every global slot AND
        /// register the harvey MCP server in every CLI's MCP config.
        /// Default mode if no flag given.
        #[arg(long)]
        global: bool,
        /// Write ONLY the MCP server registration (skip bootstrap).
        #[arg(long)]
        mcp: bool,
        /// Audit-only: report drift across all CLIs without writing.
        /// Exit code = 1 if any drift detected (CI-friendly).
        #[arg(long)]
        verify: bool,
        /// Emit drift or verification report as structured JSON on stdout.
        /// Only meaningful with `--verify`; an error otherwise.
        ///
        /// With `--memory-only --verify --host <id>... --json` (strictly
        /// read-only), emits `{schemaVersion, mode, clean, hosts: [...]}` with
        /// exit code 0 when clean and 1 when non-clean. Each host object has
        /// exact documented keys:
        /// `host` (built-in or registered custom CLI ID),
        /// `status` (`configured|missing|conflict|not-owned|revoked|revoked-block-present|refused`),
        /// `slotPath` (resolved real path of the host's slot file),
        /// `format` (`markdown|opencode-json`),
        /// `entry` (`block:makakoo:infect-memory` or `/instructions[makakoo:memory-instructions]`),
        /// `instructionFile` (generated `$MAKAKOO_HOME/bootstrap/memory-instructions.md` path for OpenCode, `null` for Markdown hosts),
        /// `upToDate` (boolean; `false` if installed pointer differs from active `MAKAKOO_HOME`),
        /// `memoryPaths` (canonicalized currently-proposed shared-memory directories),
        /// `installedMemoryPaths` (canonicalized directories currently installed, or `null`),
        /// `persistsAfterDisconnect` (canonicalized paths not erased by `makakoo uninfect --memory-only`),
        /// `legacyBlockPresent` (boolean; `true` when an owned CW-4.1 block/entry exists on disk),
        /// `residualWiring` (array of unmanaged legacy wiring labels),
        /// and `reason` (explanation string or `null`).
        ///
        /// On unreadable or malformed ownership state, `--verify --json` always
        /// emits the JSON error envelope `{"error":{"code":"state-unreadable"|"state-malformed"|"env-error","message":"..."}}`
        /// on stdout and exits with code 2 (distinct from non-clean exit 1).
        #[arg(long)]
        json: bool,
        /// Extend `--verify` to also audit per-project (`~/.claude.json`
        /// `projects[*].mcpServers.harvey`), workspace-local `.mcp.json`
        /// files, and prunable `git worktree` records. Only meaningful
        /// with `--verify`. Implies repair when combined with `--repair`.
        #[arg(long)]
        deep: bool,
        /// With `--verify --deep`, apply canonical rewrites to every
        /// zombie entry found. Without `--repair`, `--deep` is read-only.
        ///
        /// With `--memory-only --host <id>`, run a consent-checking repair-only
        /// pass: rewrites a block ONLY when an unrevoked ledger row exists for
        /// the exact `(host, resolved real path, entry)` checked under the file
        /// lock. Never clears revocation, never installs into an unledgered
        /// destination, and never creates files.
        #[arg(long)]
        repair: bool,
        /// Preview what would be written without touching any files.
        #[arg(long)]
        dry_run: bool,
        /// Restrict to a comma-separated subset of targets
        /// (claude,gemini,codex,opencode,vibe,qwen,cursor,pi,kimi).
        #[arg(long, value_delimiter = ',')]
        target: Vec<String>,
        /// Project-scoped infect: write .harvey/context.md + per-CLI
        /// derivative files (CLAUDE.md, GEMINI.md, AGENTS.md, QWEN.md,
        /// .cursor/rules/makakoo.mdc, .vibe/context.md) in the nearest
        /// project root. Mutually exclusive with --global/--mcp/--verify.
        #[arg(long)]
        local: bool,
        /// Target directory for --local. Default: current directory;
        /// walks up to find .git/ or .harvey/.
        #[arg(long, value_name = "PATH")]
        dir: Option<std::path::PathBuf>,
        /// With --local: only write derivatives for CLIs that have a
        /// ~/.<cli>/ dotdir present. Default is to write all 6 files.
        #[arg(long)]
        detect_installed_only: bool,
        /// With --local: write all 6 derivatives regardless of dotdir
        /// presence (explicit default; useful in CI to document intent).
        #[arg(long)]
        force_all: bool,
        /// With --local: strip harvey:infect-local marker blocks from
        /// derivatives, leaving .harvey/ source files untouched.
        #[arg(long)]
        remove: bool,
        /// With --local: upsert a marker block into the project root
        /// `.gitignore` listing the six derivative paths so they stop
        /// showing as untracked in `git status`. Opt-in.
        #[arg(long)]
        ignore_derivatives: bool,
        /// Confined memory-only mode: write ONLY the shared-memory pointer
        /// block (no persona, GYM hooks, skill/memory symlinks, extension
        /// hosts, MCP registrations, or orphan cleanup). Requires `--host`.
        /// Combine with `--verify` (and optionally `--json`) for a strictly
        /// read-only status and target-resolution inspection.
        ///
        /// Built-in hosts and memory slots (the host configuration directory must exist):
        /// - `codex`: `$CODEX_HOME/AGENTS.md` (default `$HOME/.codex/AGENTS.md`)
        /// - `claude`: `$HOME/.claude/CLAUDE.md` (or `$CLAUDE_CONFIG_DIR/CLAUDE.md`)
        /// - `gemini`: `$HOME/.gemini/GEMINI.md`
        /// - `opencode`: exact absolute path entry `$MAKAKOO_HOME/bootstrap/memory-instructions.md` in `instructions` inside `OPENCODE_CONFIG` -> `OPENCODE_HOME/opencode.json` -> `$XDG_CONFIG_HOME/opencode/opencode.json` -> `$HOME/.config/opencode/opencode.json`
        /// - `vibe`: `$HOME/.vibe/instructions.md`
        /// - `cursor`: `$HOME/.cursor/rules.md`
        /// - `qwen`: `$HOME/.qwen/QWEN.md`
        /// - `pi`: `$HOME/.pi/AGENTS.md`
        /// - `kimi`: the Markdown role in `$HOME/.kimi/agents/makakoo/agent.yaml`
        ///
        /// Custom hosts use the bootstrap file registered by `makakoo cli add <name>`
        /// in `$MAKAKOO_HOME/config/cli_hosts.json`. Unknown IDs exit 2 before any writes.
        ///
        /// Consent state lives in `${XDG_STATE_HOME:-$HOME/.local/state}/makakoo/memory-infect.json`
        /// (mode 0600, independent of `MAKAKOO_HOME`). Per-file writes coordinate
        /// through the shared lock protocol in
        /// `${XDG_STATE_HOME:-$HOME/.local/state}/agent-config-locks/<sha256(realpath)>.lock`
        /// (statically verifiable dead-owner reclaim on Unix; never steals live or
        /// unverifiable locks; never steals on Windows).
        #[arg(long)]
        memory_only: bool,
        /// Repeatable or comma-separated built-in or registered custom host ID for `--memory-only`.
        /// Absent hosts and unnamed hosts are never touched.
        #[arg(long = "host", value_name = "ID", value_delimiter = ',')]
        host: Vec<String>,
    },

    /// Uninfect CLI global slots — strip the Makakoo bootstrap block
    /// from every detected AI CLI host's global instructions file.
    ///
    /// Symmetric inverse of `makakoo infect --global`. Removes the
    /// marker-delimited block, deletes the instructions file if it
    /// would be left empty (infect created it → uninfect removes it),
    /// preserves any prose the user wrote around the block.
    ///
    /// With `--memory-only --host <id>`, records a durable revocation in
    /// `${XDG_STATE_HOME:-$HOME/.local/state}/makakoo/memory-infect.json`
    /// (independent of `MAKAKOO_HOME`, honored across relaunches by
    /// `infect --global`, MCP sync, drift repair, `lib-harvey-core`, and the
    /// watchdog) under the shared per-file lock in
    /// `${XDG_STATE_HOME:-$HOME/.local/state}/agent-config-locks/`, then
    /// performs ownership-safe, byte-exact undo of the memory-only block
    /// without deleting unmanaged or legacy wiring (reported as residual wiring).
    Uninfect {
        /// Restrict to a comma-separated subset of targets
        /// (claude,gemini,codex,opencode,vibe,qwen,cursor,pi,kimi).
        #[arg(long, value_delimiter = ',')]
        target: Vec<String>,

        /// Preview what would be removed without touching any files.
        #[arg(long)]
        dry_run: bool,

        /// Confined memory-only uninfect: durably revoke memory sharing for
        /// the named `--host` entries and undo owned memory-only blocks
        /// without touching user edits or other hosts.
        #[arg(long)]
        memory_only: bool,

        /// Repeatable or comma-separated host IDs for `--memory-only`: claude, gemini,
        /// codex, opencode, vibe, cursor, qwen, pi, kimi, or any registered custom CLI.
        /// Unknown IDs exit 2 before any writes.
        #[arg(long = "host", value_name = "ID", value_delimiter = ',')]
        host: Vec<String>,
    },

    /// Manage runtime-registered custom CLI hosts. Lets `makakoo infect`
    /// cover AI CLIs beyond the built-in roster (claude, gemini, codex,
    /// opencode, vibe, cursor, qwen, pi, kimi) with no recompile — the
    /// registry lives at `$MAKAKOO_HOME/config/cli_hosts.json` and is
    /// merged into every `makakoo infect` run. (`--verify` drift coverage
    /// for custom hosts is a follow-up.)
    Cli {
        #[command(subcommand)]
        cmd: CliHostCmd,
    },

    /// Manage secrets in the OS keyring.
    Secret {
        #[command(subcommand)]
        cmd: SecretCmd,
    },

    /// Plugin lifecycle — list, inspect, install, uninstall.
    Plugin {
        #[command(subcommand)]
        cmd: PluginCmd,
    },

    /// Distro management — list, install a bundle of plugins.
    Distro {
        #[command(subcommand)]
        cmd: DistroCmd,
    },

    /// Prepare `$MAKAKOO_HOME` for kernel use — non-destructive.
    ///
    /// Creates any missing kernel dirs (plugins/, state/, run/, logs/,
    /// config/) and writes a migration marker with a timestamp. Never
    /// touches existing data/, agents/, or harvey-os/. Idempotent.
    Migrate {
        /// Print the plan without creating any dirs.
        #[arg(long)]
        dry_run: bool,
    },

    /// One-shot install: distro + daemon + infect + health check.
    ///
    /// Phase F/1 umbrella command. Runs the existing `distro install`,
    /// `daemon install`, and `infect --global` pipelines in sequence
    /// and prints a unified plan+result summary. Skip individual
    /// steps with `--skip-*` flags, preview the plan with `--dry-run`.
    Install {
        /// Distro to install. Default `core`.
        #[arg(long, default_value = "core")]
        distro: String,

        /// Print what would happen without executing any step.
        #[arg(long)]
        dry_run: bool,

        /// Skip the interactive confirmation on distro install.
        #[arg(long)]
        yes: bool,

        /// Skip the `daemon install` step.
        #[arg(long)]
        skip_daemon: bool,

        /// Skip the `infect --global` step.
        #[arg(long)]
        skip_infect: bool,

        /// Skip the post-install `setup` wizard hand-off. By default a
        /// successful install offers to run `makakoo setup` interactively
        /// — use this flag in CI / unattended installs. Non-TTY installs
        /// never prompt regardless.
        #[arg(long)]
        no_setup: bool,
    },

    /// Manage user-managed write permissions — the runtime Layer-3 of
    /// the three-layer capability model (spec/CAPABILITIES.md §1.11).
    ///
    /// Grants extend Harvey's baseline sandbox without re-compiling or
    /// restarting the daemon. Default duration is 1 hour — pass
    /// `--for permanent` only for stable, reviewed access.
    ///
    ///   makakoo perms list                                   # show active grants
    ///   makakoo perms grant ~/work/                          # 1h default
    ///   makakoo perms grant ~/work/ --for 24h --label today  # time-limited
    ///   makakoo perms revoke g_20260421_abcd1234             # by id
    ///   makakoo perms purge                                  # drop expired
    ///   makakoo perms audit --since 1h                       # recent activity
    Perms {
        #[command(subcommand)]
        cmd: PermsCmd,
    },

    /// Manage JSONL session trees — list, inspect, fork, label, rewind,
    /// export. Gated by `kernel.session_tree = true` in
    /// `$MAKAKOO_HOME/config/kernel.toml` (default OFF).
    Session {
        #[command(subcommand)]
        cmd: SessionCmd,
    },

    /// Manage external AI-agent adapters — list, inspect, install, update,
    /// remove, enable/disable, status, doctor, migrate config, export.
    /// Phase A ships `list`, `info`, and `spec`; later phases add the rest.
    /// Source of truth for the manifest format: `spec/ADAPTER_MANIFEST.md`.
    Adapter {
        #[command(subcommand)]
        cmd: AdapterCmd,
    },

    /// Harvey Octopus — signed-MCP peer federation.
    ///
    /// Peer a Tytus pod, another Mac, or an SME teammate with this
    /// host so they can read/write your Brain via signed MCP. Thin
    /// passthrough to the Python `core.octopus.bootstrap_wizard`
    /// shipped with `lib-harvey-core`.
    ///
    /// Subcommands:
    ///   makakoo octopus bootstrap [--peer-name N] [--force]
    ///   makakoo octopus invite [--link] [--peer-name N] [--scope S] [--duration D]
    ///   makakoo octopus join <token-or-link> [--peer-name N] [--pubkey KEY]
    ///   makakoo octopus trust list [--all] [--json]
    ///   makakoo octopus trust revoke <peer-name> [--reason R]
    ///   makakoo octopus doctor
    Octopus {
        /// Arguments forwarded verbatim to the Python wizard.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Opt-in Brain Network federation across Makakoo installs.
    ///
    /// Thin wrapper around the `skill-brain-network` plugin. Keeps the
    /// core Brain ignorant of peers while giving operators a stable UX:
    ///   makakoo network doctor
    ///   makakoo network activate --peer-name donna-vps --bind tailscale
    ///   makakoo network peer add donna-vps --endpoint http://100.x.y.z:8765/rpc
    ///   makakoo network search donna-vps "query"
    Network {
        /// Arguments forwarded verbatim to the brain-network plugin.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Emit a shell completion script for the chosen shell.
    ///
    /// Write the output to the shell's completion path to enable
    /// tab completion for `makakoo` subcommands, flags, and distro
    /// names. Example installs:
    ///
    ///   zsh:  makakoo completion zsh  > ~/.zfunc/_makakoo
    ///         (ensure `fpath+=~/.zfunc` in .zshrc before compinit)
    ///
    ///   bash: makakoo completion bash > /usr/local/etc/bash_completion.d/makakoo
    ///         (or ~/.local/share/bash-completion/completions/makakoo on Linux)
    ///
    ///   fish: makakoo completion fish > ~/.config/fish/completions/makakoo.fish
    ///
    /// For dynamic completion of installed plugin names, pair with
    /// `makakoo plugin list --json | jq -r '.[].name'` in a shell-
    /// specific completion function (documented in install/completions/).
    Completion {
        /// Target shell. Supported: bash, zsh, fish, elvish, powershell.
        shell: clap_complete::Shell,
    },

    /// Create, run, inspect, and validate Makakoo agent slots.
    ///
    /// New slots compile an `AgentSpec` into a supervised DeepSeek Harness
    /// runtime. Legacy plugin lifecycle hooks remain available for slots that
    /// have not migrated yet.
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },

    /// Persistent child-agent work sessions — open/eval/read/gate without flooding parent context.
    AgentSession {
        #[command(subcommand)]
        cmd: AgentSessionCmd,
    },

    /// Bounded reads from Makakoo handles such as `agent-artifact://...`.
    Handle {
        #[command(subcommand)]
        cmd: HandleCmd,
    },

    /// S3 endpoint operations — bootstrap the Makakoo-owned service
    /// keypair against the local Garage instance.
    ///
    /// Subcommands:
    ///   makakoo s3 bootstrap [--force-rotate]
    S3 {
        #[command(subcommand)]
        cmd: S3Cmd,
    },

    /// Bucket lifecycle — create / grant / revoke / expire on top of
    /// the local Garage backend (v0.7.1; AWS/R2/B2/Minio land in v0.8).
    ///
    /// Subcommands:
    ///   makakoo bucket create   <name>  [--ttl <dur>] [--quota <size>]
    ///   makakoo bucket list                                   [--json]
    ///   makakoo bucket info     <name>                        [--json]
    ///   makakoo bucket grant    <name> --to <label> --perms <r,w>
    ///                                                         [--ttl <dur>]
    ///   makakoo bucket revoke   <grant-id>
    ///   makakoo bucket expire                  -- run TTL purge now
    ///   makakoo bucket deny-all <name>  [--ttl <dur>]
    Bucket {
        #[command(subcommand)]
        cmd: BucketCmd,
    },

    /// Docs MCP server — Makakoo OS documentation over MCP/stdio.
    ///
    /// Run with `--stdio` to serve `makakoo_docs_search / read / list / topic`
    /// tools over JSON-RPC on stdin/stdout. Wire into your AI CLI's MCP
    /// config — see docs/docs-mcp-setup.md.
    ///
    ///   makakoo docs-mcp --stdio
    DocsMcp {
        /// Run as a stdio JSON-RPC MCP server. Required.
        #[arg(long)]
        stdio: bool,
    },

    /// Docs corpus management.
    ///
    /// Subcommands:
    ///   makakoo docs update [--from-github] [--from-branch <branch>]
    ///
    /// `update` fetches the latest `docs/` + `spec/` from GitHub,
    /// rebuilds the FTS5 index, and writes it to
    /// `~/.makakoo/docs-cache/index.db`. The MCP server prefers this
    /// cache over the baked-in corpus on next start.
    Docs {
        #[command(subcommand)]
        cmd: DocsCmd,
    },
}

#[derive(Args, Debug, Clone)]
pub struct UpgradeArgs {
    /// Print the update plan without spawning anything.
    #[arg(long)]
    pub dry_run: bool,
    /// After a successful update, run `makakoo infect --global`
    /// and verify drift so every CLI host reloads bootstrap fragments.
    #[arg(long)]
    pub reinfect: bool,
    /// Override auto-detection. Valid: `cargo`, `brew`,
    /// `curl-pipe`. Use only if the detector picks the wrong
    /// method.
    #[arg(long)]
    pub method: Option<String>,
    /// For Cargo updates: explicit local source path. Falls back
    /// to `MAKAKOO_SOURCE_PATH` env var, then defaults to the
    /// public Git repo.
    #[arg(long)]
    pub source: Option<String>,
    /// For curl-pipe updates: override the install script URL.
    /// Default: https://makakoo.com/install.sh
    #[arg(long)]
    pub install_script_url: Option<String>,
    /// Update only the `makakoo` kernel binary, not `makakoo-mcp`.
    #[arg(long, conflicts_with = "only_mcp")]
    pub only_kernel: bool,
    /// Update only the `makakoo-mcp` binary, not the kernel.
    #[arg(long)]
    pub only_mcp: bool,
    /// Do not restart an installed daemon after a successful update.
    /// (Also honored via MAKAKOO_UPDATE_NO_DAEMON_RESTART=1.) The
    /// manual `makakoo daemon restart` hint is printed instead.
    #[arg(long)]
    pub no_daemon_restart: bool,
}

#[derive(Subcommand, Debug)]
pub enum EmbedCmd {
    /// Download and verify multilingual E5 small int8 and its tokenizer.
    Install {
        /// Emit progress as newline-delimited JSON.
        #[arg(long)]
        json: bool,
    },
    /// Verify the local bundle and report its size and vector dimension.
    Status {
        /// Emit one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Remove the downloaded model and tokenizer, but keep the Brain index.
    Remove,
}

/// `makakoo docs <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum DocsCmd {
    /// Fetch the latest docs from GitHub and rebuild the local FTS5
    /// cache at `~/.makakoo/docs-cache/index.db`.
    Update {
        /// Fetch from `github.com/makakoo/makakoo-os` (default behaviour;
        /// currently the only supported source).
        #[arg(long, default_value_t = true)]
        from_github: bool,

        /// Override the branch to fetch (default: `main`).
        #[arg(long, value_name = "BRANCH")]
        from_branch: Option<String>,
    },
}

/// `makakoo s3 <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum S3Cmd {
    /// Bootstrap the `makakoo-s3-service` keypair against the local
    /// Garage admin API. Idempotent — re-running is a no-op when the
    /// keypair already exists in the keychain. Designed to be called
    /// by `plugins-core/garage-store/bin/garage-wrapper.sh` as a
    /// fire-and-forget after `garage server` reaches ready state, and
    /// by operators who need the key present before Phase C bucket ops.
    Bootstrap {
        /// Delete the existing keypair (in Garage + keychain) and
        /// generate a fresh one. Emits `s3.service_key_rotated` event.
        #[arg(long)]
        force_rotate: bool,
    },

    /// Manage the multi-backend S3 endpoint registry —
    /// `$MAKAKOO_HOME/config/s3_endpoints.json` + per-endpoint
    /// credentials in the OS keychain.
    Endpoint {
        #[command(subcommand)]
        cmd: S3EndpointCmd,
    },
}

/// `makakoo s3 endpoint <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum S3EndpointCmd {
    /// List every registered endpoint. Default endpoint marked with `*`.
    List {
        /// Emit JSON instead of the default table.
        #[arg(long)]
        json: bool,
    },

    /// Register a new endpoint and store its credentials in the keychain.
    Add {
        /// Endpoint name — referenced by `--endpoint` flags later.
        name: String,
        /// Endpoint URL (e.g. `https://s3.amazonaws.com`).
        #[arg(long)]
        url: String,
        /// AWS region string (e.g. `us-east-1` for AWS, `garage` for
        /// the local Garage backend).
        #[arg(long)]
        region: String,
        /// Backend kind. Drives backend-specific quirks Phase C wires up.
        #[arg(long, value_parser = ["garage-local", "aws", "r2", "b2", "minio"])]
        kind: String,
        /// Access key ID.
        #[arg(long)]
        access_key: String,
        /// Secret access key.
        #[arg(long)]
        secret_key: String,
        /// Permit JSON-file fallback when keychain write fails. Without
        /// this flag, a keychain failure refuses the operation rather
        /// than silently downgrading to plaintext-on-disk creds.
        #[arg(long)]
        allow_file_creds: bool,
    },

    /// Remove an endpoint. Wipes its keychain entry too.
    Remove {
        /// Endpoint name.
        name: String,
    },

    /// Set which endpoint is used when `--endpoint` is omitted.
    Default {
        /// Endpoint name.
        name: String,
    },

    /// Health-probe an endpoint by attempting `ListBuckets`. Reports
    /// OK / auth-fail / network-fail / endpoint-404.
    Test {
        /// Endpoint name (defaults to the registered default).
        name: Option<String>,
    },
}

/// `makakoo bucket <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum BucketCmd {
    /// Create a new bucket on the chosen backend (default: local Garage).
    /// Default TTL is 7 days; default quota is 10 GB. Pass
    /// `--ttl permanent` or `--quota unlimited` with `--confirm-yes-really`
    /// to override.
    Create {
        /// Bucket name. 3–63 chars, lowercase letters / digits / dot /
        /// hyphen only; must start + end with alphanumeric. No
        /// underscores. Validated Makakoo-side BEFORE backend dispatch.
        name: String,

        /// Backend endpoint name (defaults to registry default).
        /// Garage-only in v0.7.1; non-Garage backends raise
        /// `NotImplementedError`-equivalent CLI errors with v0.8 pointer.
        #[arg(long)]
        endpoint: Option<String>,

        /// TTL — `30m | 1h | 24h | 7d | permanent`. Default `7d`.
        #[arg(long, default_value = "7d")]
        ttl: String,

        /// Hard quota — e.g. `100M`, `1G`, `10G`, or `unlimited`.
        /// Default `10G`.
        #[arg(long, default_value = "10G")]
        quota: String,

        /// Required to use `--ttl permanent` or `--quota unlimited`.
        #[arg(long)]
        confirm_yes_really: bool,
    },

    /// List buckets known to Makakoo on the chosen backend.
    List {
        /// Backend endpoint name (default: every registered endpoint).
        #[arg(long)]
        endpoint: Option<String>,
        /// Emit JSON instead of the default table.
        #[arg(long)]
        json: bool,
    },

    /// Show one bucket's metadata (TTL, quota, usage %, grants).
    Info {
        /// Bucket name.
        name: String,
        /// Emit JSON instead of the default human view.
        #[arg(long)]
        json: bool,
    },

    /// Grant a per-bucket scoped sub-keypair to a labeled consumer.
    /// Returns `(endpoint_url, access_key, secret_key, expires_at)` on
    /// stdout; the caller wires these into their own boto3 / aws-cli /
    /// rclone config.
    Grant {
        /// Bucket name.
        bucket: String,
        /// Human-readable label for the grantee — appears in
        /// `makakoo perms list` and audit log.
        #[arg(long)]
        to: String,
        /// Comma-separated permission set: `read`, `read,write`, or
        /// `read,write,owner`.
        #[arg(long, default_value = "read,write")]
        perms: String,
        /// TTL — `30m | 1h | 24h | 7d | permanent`. Default `1h`.
        #[arg(long, default_value = "1h")]
        ttl: String,
        /// Required to use `--ttl permanent`.
        #[arg(long)]
        confirm_yes_really: bool,
        /// Emit JSON instead of the default human view.
        #[arg(long)]
        json: bool,
    },

    /// Revoke a bucket grant by its ID. Atomic 3-state transition:
    /// `active → revoking → revoked`. SANCHO retries the backend
    /// delete every 60s if the first attempt fails (lope-1, qwen).
    Revoke {
        /// Grant ID (as printed by `bucket grant` or `perms list`).
        grant_id: String,
    },

    /// Run the SANCHO `bucket-expire` task once, synchronously. Walks
    /// the bucket registry, purges TTL'd buckets and TTL'd grants.
    Expire {
        /// Don't actually delete anything — just print what would happen.
        #[arg(long)]
        dry_run: bool,
    },

    /// Emergency stop: flip a bucket flag that makes Garage 403 every
    /// read/write, including those carrying a still-valid presigned URL.
    /// Mirrors the `LD#12 path 2` revocation semantics.
    DenyAll {
        /// Bucket name.
        name: String,
        /// TTL — flag clears automatically after this duration. Default
        /// `1h`. `--ttl permanent` requires `--confirm-yes-really`.
        #[arg(long, default_value = "1h")]
        ttl: String,
        /// Required to use `--ttl permanent`.
        #[arg(long)]
        confirm_yes_really: bool,
    },
}

/// `makakoo agent-session <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum AgentSessionCmd {
    /// Open a durable queued agent session.
    Open {
        #[arg(long)]
        name: String,
        #[arg(long)]
        role: String,
        #[arg(long)]
        task: String,
        #[arg(long)]
        workspace: std::path::PathBuf,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List agent sessions.
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        include_closed: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show one session by name or id.
    Status {
        name_or_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Evaluate a queued/running session synchronously in this process.
    Eval {
        name_or_id: String,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Override the original task text for this sync evaluation.
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read this session's result handle.
    Read {
        name_or_id: String,
        #[arg(long, conflicts_with_all = ["head", "tail"])]
        section: Option<String>,
        #[arg(long, conflicts_with_all = ["section", "tail"])]
        head: Option<usize>,
        #[arg(long, conflicts_with_all = ["section", "head"])]
        tail: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Close/archive a session.
    Close {
        name_or_id: String,
        #[arg(long)]
        cancel: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run a structured verification gate attached to a session.
    Gate {
        name_or_id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        cwd: std::path::PathBuf,
        #[arg(long)]
        cmd: String,
        #[arg(long)]
        json: bool,
    },
    /// List gates for a session.
    Gates {
        name_or_id: String,
        #[arg(long)]
        json: bool,
    },
}

/// `makakoo handle <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum HandleCmd {
    /// Read bounded content from a handle.
    Read {
        handle: String,
        #[arg(long, conflicts_with_all = ["head", "tail", "section", "jsonpath"])]
        summary: bool,
        #[arg(long, conflicts_with_all = ["summary", "tail", "section", "jsonpath"])]
        head: Option<usize>,
        #[arg(long, conflicts_with_all = ["summary", "head", "section", "jsonpath"])]
        tail: Option<usize>,
        #[arg(long, conflicts_with_all = ["summary", "head", "tail", "jsonpath"])]
        section: Option<String>,
        #[arg(long, conflicts_with_all = ["summary", "head", "tail", "section"])]
        jsonpath: Option<String>,
        #[arg(long, default_value_t = 8192)]
        max_bytes: usize,
        #[arg(long)]
        json: bool,
    },
}

/// `makakoo agent <subcommand>`.
// variant size disparity accepted; boxing is a tracked follow-up
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub enum AgentCmd {
    /// Start a supervised agent slot, or a legacy plugin lifecycle hook.
    Start {
        /// Slot id or legacy plugin name.
        name: String,
    },
    /// Send a prompt to a running DeepSeek Harness slot.
    Prompt {
        /// Slot id.
        slot: String,
        /// Prompt text. Quote multi-word prompts in the shell.
        prompt: String,
        /// Durable DSH session id used for continuation.
        #[arg(long, default_value = "cli-default")]
        session: String,
    },
    /// Stop a supervised agent slot, or a legacy plugin lifecycle hook.
    Stop {
        /// Slot id or legacy plugin name.
        name: String,
    },
    /// Show runtime state for an agent slot or legacy plugin.
    Status {
        /// Slot id or legacy plugin name.
        name: String,
    },
    /// Probe a slot's DSH loopback endpoint, or run a legacy plugin's
    /// `[entrypoint].health` script (exits 0 if up).
    Health {
        /// Slot id or legacy plugin name.
        name: String,
        /// Also ask the slot's LLM route whether it can serve a
        /// multi-turn tool call, by sending a synthetic request that
        /// already contains a tool call and its result. Reports the
        /// upstream status and message on refusal. Does not start the
        /// slot and does not consume an agent turn.
        #[arg(long)]
        probe: bool,
    },

    // ── Multi-bot subagent registry (Phase 2) ─────────────────────
    /// List every configured slot in `~/MAKAKOO/config/agents/*.toml`.
    List {
        /// Emit JSON instead of the human table.
        #[arg(long)]
        json: bool,
    },
    /// Print the resolved TOML for one slot, with secret fields redacted.
    Show {
        /// Slot id (matches the TOML filename stem).
        slot: String,
        /// Emit JSON instead of TOML.
        #[arg(long)]
        json: bool,
    },
    /// Validate the declared runtime, generated dependencies, transports,
    /// and secret references without starting the agent or calling a channel.
    Validate {
        /// Slot id.
        slot: String,
    },
    /// Validate a declarative agent spec without creating anything.
    /// `path` may be a file (`.yaml`/`.yml`/`.toml`), a directory
    /// (non-recursive glob), or `.` to scan the current folder.
    /// Field-level errors are printed per spec. Exits 0 if all
    /// specs validate, 1 otherwise.
    ValidateSpec {
        /// Path to a spec file or directory of specs.
        path: std::path::PathBuf,
    },
    /// Interactively create a starter spec at PATH. With `--minimal`,
    /// emits a 10-line "hello world" spec. The project default
    /// (see `makakoo agent provider-set`) is used as the initial model
    /// choice; the user can accept it or pick a different one.
    InitSpec {
        /// Path to write the spec to.
        path: std::path::PathBuf,
        /// Emit a 10-line "hello world" spec (no channels, triggers,
        /// tools, or scope — just name, description, model, instructions).
        #[arg(long)]
        minimal: bool,
    },
    /// Set the project-level LLM default (e.g.
    /// `switchailocal/ail-compound`). Read by `init-spec` and
    /// `create` when the spec's `model` is empty.
    ProviderSet {
        /// Provider ID (e.g. `switchailocal`, `ollama`, `anthropic`,
        /// `openai`).
        provider: String,
        /// Optional model name. If omitted, uses the provider's
        /// `default_model` from `discover_providers()`.
        model: Option<String>,
    },
    /// Print the project-level LLM default. Prints
    /// "No project default set." if none is configured.
    ProviderGet,
    /// Inventory existing `agent-*` plugins with their migration
    /// status (active / migrated / pending). Does NOT migrate them.
    Inventory {
        /// Emit JSON instead of the human table.
        #[arg(long)]
        json: bool,
    },
    /// Create a new slot from a spec (--specs <PATH>) or from the
    /// Telegram/Slack quick-start flags. DeepSeek Harness is the
    /// default execution engine; set MAKAKOO_AGENT_ENGINE=flue only
    /// for the legacy compatibility scaffolder.
    Create {
        /// Slot id (also the TOML filename). Optional with --specs:
        /// the spec's `name` becomes the slot id. Required for
        /// quick-start (Telegram/Slack flags).
        slot: Option<String>,
        /// Display name shown in `agent list` Name column. Defaults
        /// to the slot id if unset.
        #[arg(long)]
        name: Option<String>,
        /// Per-agent persona snippet. Use `null` to inherit the
        /// canonical bootstrap (HARVEY_SYSTEM_PROMPT) — same as
        /// omitting the flag.
        #[arg(long)]
        persona: Option<String>,
        /// Allowed filesystem paths (comma-separated). The slot's
        /// scope for read/write tool access.
        #[arg(long, value_name = "PATHS", value_delimiter = ',')]
        allowed_paths: Vec<String>,
        /// Forbidden paths (comma-separated). Overrides
        /// allowed_paths.
        #[arg(long, value_name = "PATHS", value_delimiter = ',')]
        forbidden_paths: Vec<String>,
        /// Tool whitelist (comma-separated tool names).
        #[arg(long, value_name = "TOOLS", value_delimiter = ',')]
        tools: Vec<String>,
        /// Telegram bot token. Triggers single-Telegram-transport
        /// mode. The token is stored as inline_secret_dev — for
        /// production move it to env or makakoo secret.
        #[arg(long, value_name = "TOKEN")]
        telegram_token: Option<String>,
        /// Telegram allowed_users (comma-separated chat_ids).
        #[arg(long, value_name = "IDS", value_delimiter = ',')]
        telegram_allowed: Vec<String>,
        /// Slack bot token (`xoxb-…`). Triggers single-Slack-
        /// transport mode. Requires --slack-app-token + --slack-team.
        #[arg(long, value_name = "TOKEN")]
        slack_bot_token: Option<String>,
        /// Slack app token (`xapp-…`).
        #[arg(long, value_name = "TOKEN")]
        slack_app_token: Option<String>,
        /// Slack team_id (`T0123ABCD`).
        #[arg(long, value_name = "TEAM")]
        slack_team: Option<String>,
        /// Slack allowed_users (comma-separated `U…` ids).
        #[arg(long, value_name = "USERS", value_delimiter = ',')]
        slack_allowed: Vec<String>,
        /// Skip the config-only credential check (secret-reference
        /// resolution). Use for offline scaffold of a slot whose
        /// tokens you'll fix up afterward.
        #[arg(long)]
        skip_credential_check: bool,
        /// Skip the automatic `npm install` in the generated project.
        /// The slot is still created; run the install by hand before
        /// `makakoo agent start`. Also honoured via
        /// MAKAKOO_SKIP_DEPS_INSTALL for scripted/offline provisioning.
        #[arg(long)]
        no_install: bool,
        /// Output dir for the generated runtime project.
        /// Defaults to $MAKAKOO_HOME/agents-dsh/<slot>.
        #[arg(long, value_name = "DIR")]
        out: Option<std::path::PathBuf>,
        /// Path to a declarative spec file (`.yaml`/`.yml`/`.toml`),
        /// directory of specs, or `.` to scan the current folder.
        /// Mutually exclusive with the inline transport flags
        /// (--telegram-token, --slack-*). The spec is the new
        /// canonical source of truth; quick-start flags are kept
        /// for ergonomic ad-hoc creation.
        #[arg(long, value_name = "PATH")]
        specs: Option<std::path::PathBuf>,
    },

    /// Migrate the legacy HarveyChat (`Olibia`) bot from
    /// `data/chat/config.json` to a `harveychat` subagent slot.
    /// Idempotent: re-running on an already-migrated slot is a no-op.
    MigrateHarveychat,

    /// Restart a slot's supervisor (= stop then start).
    Restart {
        /// Slot id (or legacy plugin name).
        name: String,
    },

    /// Destroy a slot interactively. Stops the supervisor (if
    /// running), archives the TOML + data dir to
    /// `$MAKAKOO_HOME/archive/agents/<slot>-<unix_ts>/`, and lists
    /// any direct `secret_ref = "..."` literals found in the TOML
    /// (the operator decides whether to revoke them via the
    /// separate `--revoke-secrets` flag).
    Destroy {
        /// Slot id to destroy.
        slot: String,
        /// Skip the destroy confirmation prompt. Does NOT
        /// auto-revoke secrets.
        #[arg(long)]
        yes: bool,
        /// Also revoke detected secrets from the keyring after a
        /// successful destroy. Off by default.
        #[arg(long)]
        revoke_secrets: bool,
        /// No-op flag accepted for explicit clarity (secrets are
        /// preserved by default already).
        #[arg(long)]
        keep_secrets: bool,
        /// Required to destroy the legacy `harveychat` slot. Without
        /// it, attempting to destroy `harveychat` is rejected to
        /// protect the legacy Olibia conversation history.
        #[arg(long)]
        really_destroy_harveychat: bool,
    },

    /// Tail the per-machine audit log (Phase 12). Surface scope
    /// violations, secret resolutions, slot lifecycle, webhook
    /// signature failures, fault tests, etc.
    Audit {
        /// Number of most-recent events to show. Default 50.
        #[arg(long, default_value_t = 50)]
        last: usize,
        /// Filter to a single audit kind (e.g. `scope_tool`,
        /// `webhook_invalid_signature`, `rate_limit`).
        #[arg(long)]
        kind: Option<String>,
        /// Emit JSON lines instead of the human table.
        #[arg(long)]
        json: bool,
    },

    /// Run the fault-injection scenario suite (Phase 12 / Q11).
    /// Gated behind `MAKAKOO_DEV_FAULTS=1` so production cannot
    /// trigger. All scenarios are mock-only — no real transport
    /// credentials, no network calls.
    TestFaults {
        /// Run a single scenario by name (kebab-case, e.g.
        /// `gateway-sigterm`). Default: run the entire suite.
        #[arg(long)]
        scenario: Option<String>,
        /// Emit JSON lines instead of the human report.
        #[arg(long)]
        json: bool,
    },

    // ── Internal: invoked by launchd / systemd, NOT for direct use. ──
    /// Internal: the long-running per-slot supervisor process. The
    /// LaunchAgent plist / systemd unit invokes this. Users should
    /// never run it directly.
    #[command(name = "_supervisor", hide = true)]
    Supervisor {
        /// Slot id to supervise.
        #[arg(long)]
        slot: String,
    },
}

/// `makakoo plugin <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum PluginCmd {
    /// List every installed plugin with version + hash.
    List {
        /// Emit JSON instead of the default table.
        #[arg(long)]
        json: bool,
    },

    /// Show the parsed manifest + lock entry for one plugin.
    Info {
        /// Plugin name as declared in its `plugin.toml`.
        name: String,
    },

    /// Install a plugin from a local path, a git URL, or an HTTPS tarball.
    ///
    /// Accepted `<source>` shapes:
    ///   - `path/to/dir`                      — local directory (or use `--core`)
    ///   - `git+<url>[@<ref>]`                — git repo pinned to tag or 40-char SHA
    ///   - `https://.../x.tar.gz`             — tarball (requires `--sha256`)
    ///   - bare name + `--core`               — resolves against `plugins-core/`
    Install {
        /// Source — see shapes above.
        source: String,

        /// Resolve `source` against `$MAKAKOO_PLUGINS_CORE` (or the
        /// `plugins-core/` dir under the current repo).
        #[arg(long)]
        core: bool,

        /// Expected blake3 of the plugin source tree. Takes precedence
        /// over the value declared in the manifest.
        #[arg(long)]
        blake3: Option<String>,

        /// Expected sha256 of the tarball bytes. Required for tarball
        /// sources (`https://...`). Ignored for path and git sources.
        #[arg(long)]
        sha256: Option<String>,

        /// Permit non-tag-non-SHA git refs (e.g. `main`, `master`,
        /// branch names). Without this flag, git+<url>@<ref> requires
        /// the ref to be a semver tag or 40-char SHA.
        #[arg(long)]
        allow_unstable_ref: bool,

        /// Bypass risk check and block for high/critical security findings.
        #[arg(long)]
        allow_risk: bool,

        /// Acknowledgement explanation required when --allow-risk is specified.
        #[arg(long)]
        risk_ack: Option<String>,

        /// Skip SkillSpector static security scan (only permitted for local path installs).
        #[arg(long)]
        no_skill_scan: bool,
    },

    /// Remove an installed plugin. With `--purge`, also wipe its state dir.
    Uninstall {
        /// Plugin name.
        name: String,

        /// Wipe the plugin's state dir in addition to its install dir.
        #[arg(long)]
        purge: bool,
    },

    /// Soft-enable a previously-disabled plugin without reinstalling.
    /// The plugin directory stays untouched; the `plugins.lock` entry
    /// flips `enabled = true` and the next registry load picks it up.
    Enable {
        /// Plugin name.
        name: String,
    },

    /// Soft-disable a plugin without uninstalling. SANCHO task
    /// registration + MCP tool exposure + infect fragment emission all
    /// skip the plugin on the next registry load; nothing on disk changes.
    Disable {
        /// Plugin name.
        name: String,
    },

    /// Re-fetch + reinstall the plugin from its recorded source.
    ///
    /// Path-sourced plugins: uninstall + reinstall from the recorded
    /// directory. Git-sourced plugins: refetch upstream ref, diff manifest
    /// hash, prompt on capability drift (override with `--yes`), then
    /// reinstall. Tarball-sourced plugins: surface hint to reinstall
    /// with a fresh `--sha256` (v0.4 restricts tarball auto-update).
    /// Preserves the plugin's enabled / disabled flag across the
    /// reinstall. State directories are preserved (no `--purge`).
    Update {
        /// Plugin name. Required unless `--all` is set.
        #[arg(required_unless_present = "all")]
        name: Option<String>,

        /// Update every updatable (git + tarball) plugin. Per-plugin
        /// failures log + skip; the batch continues.
        #[arg(long)]
        all: bool,

        /// Skip the manifest-drift re-trust prompt. Dangerous — only
        /// use when you trust upstream unconditionally.
        #[arg(long)]
        yes: bool,
    },

    /// List every updatable plugin whose upstream ref has drifted. Pure
    /// dry-run; no disk state is mutated.
    Outdated {
        /// Emit JSON instead of the default table.
        #[arg(long)]
        json: bool,
    },

    /// Start a service-kind or agent-kind plugin.
    ///
    /// Service plugins: backgrounded, stdout/stderr redirected to
    /// `~/Library/Logs/makakoo/<plugin>.{out,err}.log` (macOS) or
    /// `~/.local/state/makakoo/log/` (Linux).
    /// Agent plugins: foreground exec — same as `makakoo agent start`.
    Start {
        /// Plugin name.
        name: String,
    },

    /// Stop a service-kind or agent-kind plugin.
    Stop {
        /// Plugin name.
        name: String,
    },

    /// Probe a service-kind or agent-kind plugin's health.
    /// Service plugins: probes `[service].health_endpoint` (HTTP if URL,
    /// otherwise shell) or falls back to `[entrypoint].health`.
    /// Agent plugins: same fallback chain as `makakoo agent status`.
    Status {
        /// Plugin name.
        name: String,
    },

    /// Stop then start a service-kind or agent-kind plugin.
    Restart {
        /// Plugin name.
        name: String,
    },

    /// Hidden: kernel-internal helpers a plugin's install.sh can invoke.
    /// Exposed for `makakoo-venv-bootstrap` — not part of the public
    /// CLI contract.
    #[command(hide = true)]
    Internal {
        #[command(subcommand)]
        cmd: PluginInternalCmd,
    },

    /// Batch-reinstall every plugin from `plugins-core/` into
    /// `$MAKAKOO_HOME/plugins/`. Used after a bulk source migration
    /// (e.g. the self-contained-plugins refactor) when the live install
    /// tree is frozen at the pre-migration shape.
    ///
    /// Walks the plugins-core/ source tree, reinstalls each plugin from
    /// its `[source].path` via `install_from_path`. Preserves existing
    /// enabled/disabled flags. Skips any plugin whose source is missing
    /// or malformed rather than aborting the batch.
    Sync {
        /// Only report what would be reinstalled — do not modify disk.
        #[arg(long)]
        dry_run: bool,

        /// Uninstall + reinstall when a plugin already exists. Without
        /// this flag, sync skips plugins whose target dir is occupied —
        /// safe default. With `--force`, sync calls `uninstall(name)`
        /// then `install_from_path()` atomically per-plugin, preserving
        /// state dirs (no purge). Use when upgrading from the old
        /// manifest-only install shape to self-contained plugins.
        #[arg(long)]
        force: bool,
    },
}

/// Hidden plugin-internal subcommands. Stable wire contract for shell
/// helpers like `makakoo-venv-bootstrap`; not documented publicly.
#[derive(Subcommand, Debug)]
pub enum PluginInternalCmd {
    /// Create + populate a per-plugin Python venv. Reads the target
    /// directory from `$MAKAKOO_PLUGIN_DIR` (set by the installer when
    /// it invokes `[install].unix`).
    VenvBootstrap {
        /// `editable` (default) | `pip` | `git`. `editable` runs
        /// `pip install -e .` against the plugin dir. `pip` requires
        /// `--spec`. `git` requires `--url` (optionally `--rev`).
        #[arg(long, default_value = "editable")]
        mode: String,

        /// Raw pip spec — only meaningful with `--mode pip`.
        /// e.g. `-r requirements.txt` or `requests==2.31`.
        #[arg(long)]
        spec: Option<String>,

        /// Git URL — only meaningful with `--mode git`.
        #[arg(long)]
        url: Option<String>,

        /// Git ref (tag or 40-char SHA) — only meaningful with `--mode git`.
        #[arg(long)]
        rev: Option<String>,

        /// Python binary (default `python3`).
        #[arg(long, default_value = "python3")]
        python: String,
    },
}

/// `makakoo distro <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum DistroCmd {
    /// List every distro file shipped under `distros/` plus the currently
    /// active distro (if any).
    List,

    /// Install a named distro (`minimal`, `core`, …) or a local file
    /// passed via `--from`. Resolves includes, installs every plugin in
    /// the effective list, writes `plugins.lock`.
    Install {
        /// Distro name as declared inside `distros/<name>.toml`.
        #[arg(required_unless_present = "from")]
        name: Option<String>,

        /// Install from a local distro file instead of the shipped set.
        #[arg(long)]
        from: Option<std::path::PathBuf>,

        /// Skip the interactive confirmation.
        #[arg(long)]
        yes: bool,

        /// Print what would happen without installing anything.
        #[arg(long)]
        dry_run: bool,
    },

    /// Serialize the currently-installed plugin set into a distro TOML
    /// file so it can be replayed on another machine. Reads every
    /// enabled entry from `plugins.lock` and pins each to its exact
    /// version + blake3. Disabled plugins are omitted by default so
    /// the distro replays the live runtime, not every dir on disk.
    Save {
        /// Distro name as it will appear inside the saved file and —
        /// by default — as the file stem under `distros/`.
        name: String,

        /// Where to write the distro file. Defaults to
        /// `distros/<name>.toml` if the repo's distros dir can be
        /// located (same resolution as `distro install`).
        #[arg(long)]
        out: Option<std::path::PathBuf>,

        /// Overwrite the target file if it already exists.
        #[arg(long)]
        force: bool,

        /// Include disabled plugins too. Default: emit only
        /// `enabled = true` entries so replays don't resurrect
        /// plugins the user had deliberately turned off.
        #[arg(long)]
        include_disabled: bool,
    },

    /// Lint a distro file against the restricted headless capability policy.
    /// Exits 0 if clean, 1 if any resolved plugin declares exec/shell,
    /// secret reads, MCP registration, Brain delete, unlisted network grants,
    /// or send tools.
    Lint {
        /// Path to the distro TOML file (e.g. `distros/minimal.toml`).
        path: std::path::PathBuf,

        /// Directory containing `<plugin-name>/plugin.toml` manifests.
        /// Defaults to `plugins-core/` resolved from `$MAKAKOO_PLUGINS_CORE`
        /// or the current checkout.
        #[arg(long)]
        plugins_root: Option<std::path::PathBuf>,

        /// Allowed network scope globs (repeatable), e.g.
        /// `--allow-net http://127.0.0.1:18080/*`.
        #[arg(long = "allow-net")]
        allow_net: Vec<String>,

        /// Emit machine-readable JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
}

/// `makakoo secret <subcommand>`. Writes go through the OS keyring
/// (Keychain / Secret Service / Credential Manager).
#[derive(Subcommand, Debug)]
pub enum CliHostCmd {
    /// Register a new CLI host so `makakoo infect` covers it. With no
    /// flags, autodetects the bootstrap + MCP files under `~/.<name>/`.
    Add {
        /// Host name, e.g. `grok`. Also the `~/.<name>/` config dir
        /// unless `--config-dir` overrides.
        name: String,
        /// Config dir relative to `$HOME` (default: `.<name>`).
        #[arg(long)]
        config_dir: Option<String>,
        /// Bootstrap markdown file inside the config dir. Autodetected
        /// (AGENTS.md / CLAUDE.md / GEMINI.md) when omitted; falls back
        /// to AGENTS.md.
        #[arg(long)]
        bootstrap_file: Option<String>,
        /// MCP config file inside the config dir. Autodetected
        /// (config.toml / mcp.json / settings.json) when omitted.
        #[arg(long)]
        mcp_file: Option<String>,
        /// MCP format: json-mcp-servers | json-opencode | toml-codex |
        /// toml-vibe | toml-simple. Inferred from the MCP file when omitted.
        #[arg(long)]
        mcp_format: Option<String>,
        /// Clone the bootstrap + MCP shape from a known host
        /// (grok, codex, claude, gemini, vibe).
        #[arg(long)]
        from: Option<String>,
        /// Register even if `~/.<name>/` doesn't exist yet.
        #[arg(long)]
        force: bool,
        /// Register bootstrap only — no MCP server.
        #[arg(long)]
        no_mcp: bool,
    },
    /// List registered custom hosts.
    List {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Remove a registered custom host by name.
    Remove {
        /// Host name to remove.
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum SecretCmd {
    /// Read a secret value from stdin and store it under `key`. The
    /// value is never echoed and never appears in shell history.
    Set {
        /// Canonical key name, e.g. `AIL_API_KEY`.
        key: String,
    },
    /// Retrieve a stored secret and print it to stdout.
    Get {
        /// Canonical key name.
        key: String,
    },
    /// Remove a stored secret.
    Delete {
        /// Canonical key name.
        key: String,
    },
}

/// `makakoo brain <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum BrainCmd {
    /// List registered canonical and enrichment sources.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Register a local Logseq, Obsidian, plain-Markdown, or OKF source.
    Add {
        name: String,
        #[arg(value_parser = ["logseq", "obsidian", "plain", "okf"])]
        source_type: String,
        path: std::path::PathBuf,
        /// Register the source read-only. OKF sources are always read-only.
        #[arg(long, conflicts_with = "writable")]
        read_only: bool,
        /// Allow writes into a non-OKF enrichment source. Read-only is the default.
        #[arg(long, conflicts_with = "read_only")]
        writable: bool,
    },
    /// Unregister a source without deleting its files.
    Remove { name: String },
    /// Export a registered source as an OKF v0.1 bundle.
    Export {
        #[arg(long, default_value = "okf", value_parser = ["okf"])]
        format: String,
        #[arg(long, default_value = "default")]
        source: String,
        #[arg(long)]
        out: std::path::PathBuf,
        /// Include canonical daily journals. Excluded by default.
        #[arg(long)]
        include_journals: bool,
        /// Exclude durable auto-memory from canonical exports.
        #[arg(long)]
        no_auto_memory: bool,
        /// Export only documents explicitly marked visibility: public.
        #[arg(long)]
        public: bool,
        /// Replace an existing non-empty output using staged crash recovery.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Validate an OKF v0.1 bundle. Broken internal links are warnings.
    Validate {
        bundle: std::path::PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Build an OKF v0.1 bundle from arbitrary Markdown files and/or folders.
    Ingest {
        /// Input files or directories (Markdown `.md`).
        #[arg(required = true)]
        inputs: Vec<std::path::PathBuf>,
        #[arg(long)]
        out: std::path::PathBuf,
        /// Knowledge-source name recorded in the bundle.
        #[arg(long, default_value = "files")]
        name: String,
        /// Replace an existing non-empty output using staged crash recovery.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect or explicitly rebuild a compact knowledge-folder index.
    FolderIndex {
        #[command(subcommand)]
        cmd: FolderIndexCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum FolderIndexCmd {
    /// Show model/provenance state for one folder index.
    Status {
        folder_id: String,
        #[arg(long, default_value_t = makakoo_core::superbrain::folder_index::DEFAULT_VECTOR_DIM, value_parser = parse_folder_index_dim)]
        dim: usize,
        #[arg(long)]
        json: bool,
    },
    /// Request one rebuild; active and already-current requests are no-ops.
    Rebuild {
        folder_id: String,
        #[arg(long, default_value_t = makakoo_core::superbrain::folder_index::DEFAULT_VECTOR_DIM, value_parser = parse_folder_index_dim)]
        dim: usize,
        #[arg(long)]
        json: bool,
    },
}

fn parse_folder_index_dim(raw: &str) -> Result<usize, String> {
    let dim = raw
        .parse::<usize>()
        .map_err(|_| format!("invalid dimension {raw:?}; expected 1..=512"))?;
    (1..=512)
        .contains(&dim)
        .then_some(dim)
        .ok_or_else(|| format!("invalid dimension {dim}; expected 1..=512"))
}

#[derive(Subcommand, Debug)]
pub enum MemoryCmd {
    /// Rewrite legacy `/Users/sebastian/HARVEY/` paths in `recall_log`,
    /// `recall_stats`, and `memory_promotions` to the canonical
    /// `/Users/sebastian/MAKAKOO/` form. Sprint-010 migration.
    PurgeLegacy {
        /// Report counts without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print memory pipeline diagnostics — recall_log, recall_stats,
    /// promoter gate pass-rates, last promoter run.
    Stats {
        /// Emit machine-readable JSON instead of the default table.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SanchoCmd {
    /// Run every eligible task exactly once.
    Tick,
    /// Show registered tasks and their last-run timestamps.
    Status,
}

/// `makakoo session <subcommand>`. Every subcommand refuses to run
/// unless `kernel.session_tree = true` — keeps the feature strictly
/// opt-in while G.* stabilizes.
#[derive(Subcommand, Debug)]
pub enum SessionCmd {
    /// List every session id under `$MAKAKOO_HOME/data/sessions/`.
    List {
        /// Emit JSON (one id per array entry) instead of a plain list.
        #[arg(long)]
        json: bool,
    },

    /// Print a human-readable dump of one session.
    Show {
        /// Session id (matches the JSONL file stem).
        id: String,
        /// Emit the full JSON array instead of the markdown dump.
        #[arg(long)]
        json: bool,
    },

    /// Fork a session at a specific entry into a new session id.
    ///
    /// Non-destructive: source file is untouched, a fresh `<new-id>.jsonl`
    /// is written with a re-rooted header and the kept ancestor chain.
    Fork {
        /// Source session id.
        source: String,
        /// Entry id to fork from (inclusive). Use `session show` to
        /// discover entry ids.
        #[arg(long)]
        from: String,
        /// Override the new session id. Defaults to a time-stamped
        /// derivation of the source id.
        #[arg(long)]
        new_id: Option<String>,
    },

    /// Write a named label entry on the latest entry of a session.
    /// Use `session rewind` to collapse the session back to this point.
    Label {
        /// Session id.
        id: String,
        /// Human-readable label name (unique per session).
        name: String,
    },

    /// Non-destructive rewind to a labeled checkpoint. The pre-rewind
    /// file is preserved as `<id>.<ts>.bak.jsonl` alongside.
    Rewind {
        /// Session id.
        id: String,
        /// Label name previously written via `session label`.
        label: String,
    },

    /// Export a session as Markdown, HTML, or JSON.
    ///
    /// By default prints to stdout — redirect to a file, or pass
    /// `--out <path>` to write atomically.
    Export {
        /// Session id.
        id: String,
        /// Target format.
        #[arg(long, default_value = "markdown")]
        format: String,
        /// Destination file. Default: stdout.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
}

/// `makakoo perms <subcommand>`. Manages the runtime user-grant layer
/// (`$MAKAKOO_HOME/config/user_grants.json`). See `spec/USER_GRANTS.md`
/// for the file format and `spec/CAPABILITIES.md §1.11` for the
/// three-layer model.
#[derive(Subcommand, Debug)]
pub enum PermsCmd {
    /// List active grants (omit `--all` to hide expired).
    List {
        /// Emit JSON instead of a human table.
        #[arg(long)]
        json: bool,
        /// Include expired grants in the output.
        #[arg(long)]
        all: bool,
    },

    /// Issue a new write grant. Default duration is 1 hour per LD#11.
    ///
    /// Scope refusal: `/`, `~`, `~/`, `$HOME`, empty, bare `*`, bare
    /// `**` are rejected at this handler regardless of who asks.
    /// Permanent grants outside `$MAKAKOO_HOME` require `--yes-really`.
    Grant {
        /// Path to grant write access to. `~` and `$VAR` expand at
        /// grant-time (not check-time).
        path: String,
        /// Duration: `30m` | `1h` | `24h` | `7d` | `permanent`.
        /// Natural-language phrases ("for an hour") are rejected in
        /// v1 per lope F12 / LD#15 — deferred to v0.3.1.
        #[arg(long = "for", default_value = "1h")]
        duration: String,
        /// Free-text label (≤ 80 chars; control chars stripped).
        #[arg(long)]
        label: Option<String>,
        /// Caller-surface attribution. Defaults to `cli`.
        #[arg(long, default_value = "cli")]
        plugin: String,
        /// Create the target directory if it doesn't exist.
        #[arg(long)]
        mkdir: bool,
        /// Confirm a permanent grant outside `$MAKAKOO_HOME`.
        #[arg(long = "yes-really")]
        yes_really: bool,
    },

    /// Revoke a grant by id, or by unambiguous path.
    Revoke {
        /// Grant id (e.g. `g_20260421_abcd1234`).
        id: Option<String>,
        /// Alternative: revoke by scope path. Must match exactly
        /// one active grant.
        #[arg(long)]
        path: Option<String>,
        /// Emit JSON confirmation.
        #[arg(long)]
        json: bool,
    },

    /// Drop expired grants from the store. Writes a `perms/revoke`
    /// audit entry per expired grant (reason=`expired`).
    Purge {
        /// Emit JSON (list of removed grant ids).
        #[arg(long)]
        json: bool,
    },

    /// Show recent audit entries for `perms/*` and `fs/write` verbs.
    Audit {
        /// Only entries newer than this duration (e.g. `1h`, `24h`, `7d`).
        #[arg(long)]
        since: Option<String>,
        /// Filter by plugin attribution.
        #[arg(long)]
        plugin: Option<String>,
        /// Filter by grant id (matches `scope_granted`).
        #[arg(long)]
        grant: Option<String>,
        /// Emit JSON (one entry per array element).
        #[arg(long)]
        json: bool,
    },

    /// Show detail for one grant by id.
    Show {
        /// Grant id.
        id: String,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum BuddyCmd {
    /// Print the active buddy's ASCII frame + state line.
    Status,
}

#[derive(Subcommand, Debug)]
pub enum NurseryCmd {
    /// Register a new mascot.
    Hatch {
        /// Unique mascot name.
        name: String,
        /// Species key (from the gimmick LEGO catalog).
        #[arg(long)]
        species: String,
        /// Maintainer handle (e.g. `@schkudlara`).
        #[arg(long)]
        maintainer: String,
        /// One-line job description.
        #[arg(long)]
        job: String,
    },
    /// List every mascot in the registry.
    List,
}

/// `makakoo adapter <subcommand>` — external AI-agent bridge.
#[derive(Subcommand, Debug)]
pub enum AdapterCmd {
    /// List every registered adapter. Reads `~/.makakoo/adapters/registered/`
    /// by default; override via `$MAKAKOO_ADAPTERS_HOME`.
    List {
        /// Emit JSON instead of the default table.
        #[arg(long)]
        json: bool,
        /// Also include bundled reference adapters shipped at
        /// `plugins-core/adapters/<name>/adapter.toml` that are not yet
        /// installed into the user's registry.
        #[arg(long)]
        include_bundled: bool,
    },

    /// Show the parsed manifest + canonical hash for one adapter.
    Info {
        /// Adapter name.
        name: String,
        /// Emit JSON instead of a human-readable dump.
        #[arg(long)]
        json: bool,
    },

    /// Dump the canonical adapter.toml schema description (v1) to stdout.
    /// Reads from the in-binary copy of `spec/ADAPTER_MANIFEST.md`.
    Spec,

    /// Call a registered adapter with a prompt. Reads prompt from stdin by
    /// default, or pass via `--prompt`. Writes a single JSON
    /// ValidatorResult to stdout — the same shape lope's Python
    /// `PhaseVerdict` + `ValidatorResult` dataclasses hydrate from. This
    /// is the interop seam lope's GenericAdapterValidator shells into.
    Call {
        /// Adapter name as registered (or bundled via `--bundled`).
        name: String,
        /// Provide the prompt inline instead of reading stdin.
        #[arg(long)]
        prompt: Option<String>,
        /// Request timeout in seconds.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Resolve the adapter from `plugins-core/adapters/` in addition
        /// to the registered dir.
        #[arg(long)]
        bundled: bool,
    },

    /// Install an adapter. `<source>` is either a local directory
    /// containing `adapter.toml` or a bundled reference adapter name
    /// (with `--bundled`). URL installs (git / https-tarball / pypi /
    /// npm) ship after Phase D. `--pack` treats `<source>` as a pack
    /// root and installs every `<subdir>/adapter.toml` under it.
    Install {
        /// Path to a local adapter dir, or a bundled adapter name.
        source: String,
        /// Treat `source` as a bundled reference adapter name.
        #[arg(long)]
        bundled: bool,
        /// Treat `source` as an adapters-core-style pack: walk every
        /// `<subdir>/adapter.toml` under it and install each.
        #[arg(long)]
        pack: bool,
        /// Allow unsigned URL installs (local paths are always allowed).
        #[arg(long)]
        allow_unsigned: bool,
        /// Accept the capability diff without the interactive prompt
        /// (used for scripted re-trusts).
        #[arg(long)]
        accept_re_trust: bool,
        /// Skip the install-time health check (dev loop only).
        #[arg(long)]
        skip_health_check: bool,
    },

    /// Re-run install against the currently-registered adapter's source.
    /// Detects capability / security drift and prompts (or honors
    /// --accept-re-trust).
    Update {
        /// Adapter name.
        name: String,
        /// Accept the diff without prompt.
        #[arg(long)]
        accept_re_trust: bool,
    },

    /// Remove a registered adapter. Clears the trust entry. With
    /// `--purge`, also wipes the adapter's state dir under
    /// `~/.makakoo/adapters/state/<name>/`.
    Remove {
        /// Adapter name.
        name: String,
        /// Also delete the adapter's state dir.
        #[arg(long)]
        purge: bool,
    },

    /// Enable a previously-disabled adapter (soft toggle — manifest
    /// stays on disk, the `disabled` marker is dropped).
    Enable { name: String },

    /// Disable an adapter without uninstalling it. Consumers (lope,
    /// swarm, chat) skip disabled adapters on their next registry read.
    Disable { name: String },

    /// Show a status table for every registered adapter: last call
    /// outcome, last call timestamp, last error.
    Status {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Diagnose an adapter — env presence, auth smoke, health-check,
    /// signature verify. Each check reports ✅ or ❌ with a remediation
    /// hint.
    Doctor {
        /// Adapter name.
        name: String,
        /// Emit JSON instead of the human-readable table.
        #[arg(long)]
        json: bool,
    },

    /// Fuzzy name filter across registered + bundled adapters.
    Search {
        /// Free-form substring query.
        query: String,
    },

    /// Migrate legacy lope-config providers → adapter manifests.
    /// Reads the given `~/.lope/config.json` (or equivalent), emits one
    /// `.toml` per provider entry into the registered dir.
    MigrateConfig {
        /// Path to a lope config.json file with a `providers` array.
        #[arg(value_name = "PATH")]
        path: std::path::PathBuf,
    },

    /// Dump a registered adapter's manifest as a signed tarball
    /// (adapter.toml + adapter.toml.sig). When `--sign` is omitted, the
    /// tarball contains only the manifest.
    Export {
        /// Adapter name.
        name: String,
        /// Output path (defaults to `./<name>.tar.gz`).
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },

    /// v0.6 — manage the per-peer trust store used by signed HTTP MCP
    /// (`$MAKAKOO_HOME/config/peers/trusted.keys`). Each line names a
    /// peer Makakoo install authorized to reach this one over HTTP.
    Trust {
        #[command(subcommand)]
        cmd: AdapterTrustCmd,
    },

    /// v0.6 — print this install's Ed25519 public key for peers to add
    /// to their trust files. Generates the keypair on first invocation.
    SelfPubkey {
        /// Also print the fingerprint alongside the full base64 key.
        #[arg(long)]
        with_fingerprint: bool,
    },

    /// v0.6 — scaffold a new adapter from a template. Writes an
    /// adapter.toml with the appropriate shape, installs it to the
    /// registered dir, and (unless --skip-doctor) runs `adapter doctor`
    /// on the result.
    Gen {
        /// Template shape: `openai-compat` | `subprocess` | `mcp-stdio`
        /// | `peer-makakoo`.
        #[arg(long)]
        template: String,
        /// Adapter name (lowercase, hyphens allowed).
        #[arg(long)]
        name: String,
        /// Free-form description (defaults to a template-specific string).
        #[arg(long)]
        description: Option<String>,
        /// Base URL (required for openai-compat / peer-makakoo).
        #[arg(long)]
        url: Option<String>,
        /// Env var name holding the API bearer token (openai-compat).
        /// Default: `<NAME>_API_KEY` with hyphens → underscores, uppercased.
        #[arg(long)]
        key_env: Option<String>,
        /// Model name to send in chat completions (openai-compat).
        #[arg(long)]
        model: Option<String>,
        /// Command argv (required for subprocess / mcp-stdio). Each
        /// occurrence adds one element: `--command bash --command -c`.
        #[arg(long)]
        command: Vec<String>,
        /// Adapter roles (comma-separated). Default `delegate,swarm_member`.
        #[arg(long, value_delimiter = ',')]
        roles: Vec<String>,
        /// Peer name the remote Makakoo install knows us by (required
        /// for peer-makakoo template).
        #[arg(long)]
        peer_name: Option<String>,
        /// Skip the post-gen `doctor` call (useful if the remote isn't
        /// reachable from this machine yet).
        #[arg(long)]
        skip_doctor: bool,
        /// Skip the post-gen install entirely — just render the manifest
        /// to the scratch dir and print the path.
        #[arg(long)]
        skip_install: bool,
        /// Skip the install-time health check (dev loop).
        #[arg(long)]
        skip_health_check: bool,
    },
}

/// v0.6 — peer trust subcommands.
#[derive(clap::Subcommand, Debug)]
pub enum AdapterTrustCmd {
    /// Add or replace a peer → pubkey entry.
    Add {
        /// Peer name (how this install will refer to the remote).
        name: String,
        /// Remote's Ed25519 pubkey (base64, 32 bytes decoded).
        pubkey: String,
    },
    /// List trusted peers. Prints fingerprints by default; pass
    /// `--with-keys` to include full base64 pubkeys.
    List {
        /// Include full base64 pubkey in output.
        #[arg(long)]
        with_keys: bool,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a peer by name. Silent no-op if the peer isn't in the
    /// trust file.
    Remove {
        /// Peer name.
        name: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_builds_without_panic() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parse_search_basic() {
        let cli = Cli::try_parse_from(["makakoo", "search", "harvey"]).unwrap();
        match cli.command.unwrap() {
            Commands::Search(SearchArgs { query, limit, .. }) => {
                assert_eq!(query, "harvey");
                assert_eq!(limit, 10);
            }
            _ => panic!("expected Search"),
        }
    }

    #[test]
    fn parse_search_with_limit() {
        let cli = Cli::try_parse_from(["makakoo", "search", "--limit", "5", "tytus"]).unwrap();
        if let Commands::Search(SearchArgs { query, limit, .. }) = cli.command.unwrap() {
            assert_eq!(query, "tytus");
            assert_eq!(limit, 5);
        } else {
            panic!("expected Search");
        }
    }

    #[test]
    fn parse_brain_export_okf_defaults() {
        let cli =
            Cli::try_parse_from(["makakoo", "brain", "export", "--out", "/tmp/bundle"]).unwrap();
        match cli.command.unwrap() {
            Commands::Brain {
                cmd:
                    BrainCmd::Export {
                        format,
                        source,
                        include_journals,
                        no_auto_memory,
                        public,
                        force,
                        ..
                    },
            } => {
                assert_eq!(format, "okf");
                assert_eq!(source, "default");
                assert!(!include_journals);
                assert!(!no_auto_memory);
                assert!(!public);
                assert!(!force);
            }
            _ => panic!("expected Brain::Export"),
        }
    }

    #[test]
    fn parse_brain_add_okf() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "brain",
            "add",
            "catalog",
            "okf",
            "/tmp/catalog",
            "--read-only",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Commands::Brain {
                cmd:
                    BrainCmd::Add {
                        name,
                        source_type,
                        read_only,
                        writable,
                        ..
                    },
            } => {
                assert_eq!(name, "catalog");
                assert_eq!(source_type, "okf");
                assert!(read_only);
                assert!(!writable);
            }
            _ => panic!("expected Brain::Add"),
        }
    }

    #[test]
    fn parse_brain_folder_index_rebuild() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "brain",
            "folder-index",
            "rebuild",
            "legal",
            "--dim",
            "32",
            "--json",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Commands::Brain {
                cmd:
                    BrainCmd::FolderIndex {
                        cmd:
                            FolderIndexCmd::Rebuild {
                                folder_id,
                                dim,
                                json,
                            },
                    },
            } => {
                assert_eq!(folder_id, "legal");
                assert_eq!(dim, 32);
                assert!(json);
            }
            _ => panic!("expected Brain::FolderIndex::Rebuild"),
        }
    }

    #[test]
    fn folder_index_dim_is_bounded_to_storage_contract() {
        for dim in ["0", "513"] {
            let err = Cli::try_parse_from([
                "makakoo",
                "brain",
                "folder-index",
                "status",
                "legal",
                "--dim",
                dim,
            ])
            .unwrap_err();
            assert!(err.to_string().contains("expected 1..=512"));
        }
    }

    #[test]
    fn parse_network_passthrough_args() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "network",
            "activate",
            "--peer-name",
            "donna-vps",
            "--bind",
            "tailscale",
        ])
        .unwrap();
        if let Commands::Network { args } = cli.command.unwrap() {
            assert_eq!(
                args,
                [
                    "activate",
                    "--peer-name",
                    "donna-vps",
                    "--bind",
                    "tailscale"
                ]
            );
        } else {
            panic!("expected Network");
        }
    }

    #[test]
    fn parse_query_with_top_k() {
        let cli =
            Cli::try_parse_from(["makakoo", "query", "--top-k", "3", "what is lope?"]).unwrap();
        if let Commands::Query {
            question, top_k, ..
        } = cli.command.unwrap()
        {
            assert_eq!(question, "what is lope?");
            assert_eq!(top_k, 3);
        } else {
            panic!("expected Query");
        }
    }

    #[test]
    fn parse_sancho_tick() {
        let cli = Cli::try_parse_from(["makakoo", "sancho", "tick"]).unwrap();
        matches!(
            cli.command.unwrap(),
            Commands::Sancho {
                cmd: SanchoCmd::Tick
            }
        );
    }

    #[test]
    fn parse_sancho_status() {
        let cli = Cli::try_parse_from(["makakoo", "sancho", "status"]).unwrap();
        if let Commands::Sancho { cmd } = cli.command.unwrap() {
            matches!(cmd, SanchoCmd::Status);
        } else {
            panic!("expected Sancho");
        }
    }

    #[test]
    fn parse_buddy_status() {
        let cli = Cli::try_parse_from(["makakoo", "buddy", "status"]).unwrap();
        if let Commands::Buddy { cmd } = cli.command.unwrap() {
            matches!(cmd, BuddyCmd::Status);
        } else {
            panic!("expected Buddy");
        }
    }

    #[test]
    fn parse_nursery_hatch_full() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "nursery",
            "hatch",
            "Olibia",
            "--species",
            "owl",
            "--maintainer",
            "@schkudlara",
            "--job",
            "test patrol",
        ])
        .unwrap();
        if let Commands::Nursery {
            cmd:
                NurseryCmd::Hatch {
                    name,
                    species,
                    maintainer,
                    job,
                },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "Olibia");
            assert_eq!(species, "owl");
            assert_eq!(maintainer, "@schkudlara");
            assert_eq!(job, "test patrol");
        } else {
            panic!("expected Nursery::Hatch");
        }
    }

    #[test]
    fn parse_nursery_list() {
        let cli = Cli::try_parse_from(["makakoo", "nursery", "list"]).unwrap();
        if let Commands::Nursery { cmd } = cli.command.unwrap() {
            matches!(cmd, NurseryCmd::List);
        } else {
            panic!("expected Nursery");
        }
    }

    #[test]
    fn parse_skill_with_args() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "skill",
            "canary",
            "run",
            "opencode",
            "--workspace",
            "clean",
        ])
        .unwrap();
        if let Commands::Skill { name, args } = cli.command.unwrap() {
            assert_eq!(name, "canary");
            assert_eq!(args, vec!["run", "opencode", "--workspace", "clean"]);
        } else {
            panic!("expected Skill");
        }
    }

    #[test]
    fn parse_dream() {
        let cli = Cli::try_parse_from(["makakoo", "dream"]).unwrap();
        matches!(cli.command.unwrap(), Commands::Dream);
    }

    #[test]
    fn parse_promotions_defaults() {
        let cli = Cli::try_parse_from(["makakoo", "promotions"]).unwrap();
        if let Commands::Promotions { threshold, limit } = cli.command.unwrap() {
            assert!((threshold - 0.70).abs() < 1e-6);
            assert_eq!(limit, 10);
        } else {
            panic!("expected Promotions");
        }
    }

    #[test]
    fn parse_version() {
        let cli = Cli::try_parse_from(["makakoo", "version"]).unwrap();
        matches!(cli.command.unwrap(), Commands::Version);
    }

    #[test]
    fn parse_mcp_with_passthrough_args() {
        let cli = Cli::try_parse_from(["makakoo", "mcp", "--list-tools"]).unwrap();
        if let Commands::Mcp { args } = cli.command.unwrap() {
            assert_eq!(args, vec!["--list-tools"]);
        } else {
            panic!("expected Mcp");
        }
    }

    #[test]
    fn parse_plugin_list() {
        let cli = Cli::try_parse_from(["makakoo", "plugin", "list"]).unwrap();
        match cli.command.unwrap() {
            Commands::Plugin {
                cmd: PluginCmd::List { json: false },
            } => {}
            _ => panic!("expected Plugin::List"),
        }
    }

    #[test]
    fn parse_plugin_list_json() {
        let cli = Cli::try_parse_from(["makakoo", "plugin", "list", "--json"]).unwrap();
        if let Commands::Plugin {
            cmd: PluginCmd::List { json },
        } = cli.command.unwrap()
        {
            assert!(json);
        } else {
            panic!("expected Plugin::List");
        }
    }

    #[test]
    fn parse_plugin_info() {
        let cli = Cli::try_parse_from(["makakoo", "plugin", "info", "mascot-gym"]).unwrap();
        if let Commands::Plugin {
            cmd: PluginCmd::Info { name },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "mascot-gym");
        } else {
            panic!("expected Plugin::Info");
        }
    }

    #[test]
    fn parse_plugin_install_core() {
        let cli =
            Cli::try_parse_from(["makakoo", "plugin", "install", "--core", "mascot-gym"]).unwrap();
        if let Commands::Plugin {
            cmd:
                PluginCmd::Install {
                    source,
                    core,
                    blake3,
                    ..
                },
        } = cli.command.unwrap()
        {
            assert_eq!(source, "mascot-gym");
            assert!(core);
            assert!(blake3.is_none());
        } else {
            panic!("expected Plugin::Install");
        }
    }

    #[test]
    fn parse_plugin_install_local_path() {
        let cli = Cli::try_parse_from(["makakoo", "plugin", "install", "/tmp/my-plugin"]).unwrap();
        if let Commands::Plugin {
            cmd: PluginCmd::Install { source, core, .. },
        } = cli.command.unwrap()
        {
            assert_eq!(source, "/tmp/my-plugin");
            assert!(!core);
        } else {
            panic!("expected Plugin::Install");
        }
    }

    #[test]
    fn parse_plugin_install_git_url_with_tag() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "plugin",
            "install",
            "git+https://github.com/user/plugin@v0.1.0",
        ])
        .unwrap();
        if let Commands::Plugin {
            cmd:
                PluginCmd::Install {
                    source,
                    allow_unstable_ref,
                    ..
                },
        } = cli.command.unwrap()
        {
            assert_eq!(source, "git+https://github.com/user/plugin@v0.1.0");
            assert!(!allow_unstable_ref);
        } else {
            panic!("expected Plugin::Install");
        }
    }

    #[test]
    fn parse_plugin_install_git_with_allow_unstable_ref() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "plugin",
            "install",
            "git+https://github.com/user/plugin@main",
            "--allow-unstable-ref",
        ])
        .unwrap();
        if let Commands::Plugin {
            cmd: PluginCmd::Install {
                allow_unstable_ref, ..
            },
        } = cli.command.unwrap()
        {
            assert!(allow_unstable_ref);
        } else {
            panic!("expected Plugin::Install");
        }
    }

    #[test]
    fn parse_plugin_install_tarball_with_sha256() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "plugin",
            "install",
            "https://example.com/plugin.tar.gz",
            "--sha256",
            &"a".repeat(64),
        ])
        .unwrap();
        if let Commands::Plugin {
            cmd: PluginCmd::Install { source, sha256, .. },
        } = cli.command.unwrap()
        {
            assert!(source.starts_with("https://"));
            assert_eq!(sha256.unwrap().len(), 64);
        } else {
            panic!("expected Plugin::Install");
        }
    }

    #[test]
    fn parse_plugin_internal_venv_bootstrap_editable() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "plugin",
            "internal",
            "venv-bootstrap",
            "--mode",
            "editable",
        ])
        .unwrap();
        let Commands::Plugin {
            cmd:
                PluginCmd::Internal {
                    cmd: PluginInternalCmd::VenvBootstrap { mode, .. },
                },
        } = cli.command.unwrap()
        else {
            panic!("expected Plugin::Internal::VenvBootstrap");
        };
        assert_eq!(mode, "editable");
    }

    #[test]
    fn parse_plugin_internal_venv_bootstrap_git_with_rev() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "plugin",
            "internal",
            "venv-bootstrap",
            "--mode",
            "git",
            "--url",
            "https://github.com/x/y",
            "--rev",
            "v1.2.3",
        ])
        .unwrap();
        let Commands::Plugin {
            cmd:
                PluginCmd::Internal {
                    cmd: PluginInternalCmd::VenvBootstrap { mode, url, rev, .. },
                },
        } = cli.command.unwrap()
        else {
            panic!("expected Plugin::Internal::VenvBootstrap");
        };
        assert_eq!(mode, "git");
        assert_eq!(url.as_deref(), Some("https://github.com/x/y"));
        assert_eq!(rev.as_deref(), Some("v1.2.3"));
    }

    #[test]
    fn parse_plugin_uninstall_with_purge() {
        let cli = Cli::try_parse_from(["makakoo", "plugin", "uninstall", "mascot-gym", "--purge"])
            .unwrap();
        if let Commands::Plugin {
            cmd: PluginCmd::Uninstall { name, purge },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "mascot-gym");
            assert!(purge);
        } else {
            panic!("expected Plugin::Uninstall");
        }
    }

    #[test]
    fn parse_distro_list() {
        let cli = Cli::try_parse_from(["makakoo", "distro", "list"]).unwrap();
        matches!(
            cli.command.unwrap(),
            Commands::Distro {
                cmd: DistroCmd::List
            }
        );
    }

    #[test]
    fn parse_distro_install_named() {
        let cli = Cli::try_parse_from(["makakoo", "distro", "install", "core", "--yes"]).unwrap();
        if let Commands::Distro {
            cmd:
                DistroCmd::Install {
                    name,
                    from,
                    yes,
                    dry_run,
                },
        } = cli.command.unwrap()
        {
            assert_eq!(name.as_deref(), Some("core"));
            assert!(from.is_none());
            assert!(yes);
            assert!(!dry_run);
        } else {
            panic!("expected Distro::Install");
        }
    }

    #[test]
    fn parse_daemon_restart() {
        let cli = Cli::try_parse_from(["makakoo", "daemon", "restart"]).unwrap();
        match cli.command.unwrap() {
            Commands::Daemon {
                cmd: crate::daemon::DaemonCmd::Restart,
            } => {}
            _ => panic!("expected Daemon::Restart"),
        }
    }

    #[test]
    fn parse_daemon_run_headless() {
        let cli = Cli::try_parse_from(["makakoo", "daemon", "run", "--headless"]).unwrap();
        match cli.command.unwrap() {
            Commands::Daemon {
                cmd: crate::daemon::DaemonCmd::Run { headless },
            } => assert!(headless),
            _ => panic!("expected Daemon::Run"),
        }
    }

    #[test]
    fn parse_distro_lint() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "distro",
            "lint",
            "distros/minimal.toml",
            "--allow-net",
            "http://127.0.0.1:18080/*",
            "--json",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Commands::Distro {
                cmd:
                    DistroCmd::Lint {
                        path,
                        plugins_root,
                        allow_net,
                        json,
                    },
            } => {
                assert_eq!(path, std::path::PathBuf::from("distros/minimal.toml"));
                assert!(plugins_root.is_none());
                assert_eq!(allow_net, vec!["http://127.0.0.1:18080/*".to_string()]);
                assert!(json);
            }
            _ => panic!("expected Distro::Lint"),
        }
    }

    #[test]
    fn parse_install_defaults() {
        let cli = Cli::try_parse_from(["makakoo", "install"]).unwrap();
        if let Commands::Install {
            distro,
            dry_run,
            yes,
            skip_daemon,
            skip_infect,
            no_setup,
        } = cli.command.unwrap()
        {
            assert_eq!(distro, "core");
            assert!(!dry_run);
            assert!(!yes);
            assert!(!skip_daemon);
            assert!(!skip_infect);
            assert!(!no_setup);
        } else {
            panic!("expected Install");
        }
    }

    #[test]
    fn parse_install_with_flags() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "install",
            "--distro",
            "minimal",
            "--dry-run",
            "--skip-daemon",
        ])
        .unwrap();
        if let Commands::Install {
            distro,
            dry_run,
            skip_daemon,
            skip_infect,
            ..
        } = cli.command.unwrap()
        {
            assert_eq!(distro, "minimal");
            assert!(dry_run);
            assert!(skip_daemon);
            assert!(!skip_infect);
        } else {
            panic!("expected Install");
        }
    }

    #[test]
    fn parse_agent_session_open() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "agent-session",
            "open",
            "--name",
            "w",
            "--role",
            "general",
            "--task",
            "do",
            "--workspace",
            ".",
            "--json",
        ])
        .unwrap();
        if let Commands::AgentSession {
            cmd:
                AgentSessionCmd::Open {
                    name,
                    role,
                    task,
                    json,
                    ..
                },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "w");
            assert_eq!(role, "general");
            assert_eq!(task, "do");
            assert!(json);
        } else {
            panic!("expected AgentSession::Open");
        }
    }

    #[test]
    fn parse_handle_read_section() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "handle",
            "read",
            "agent-artifact://x",
            "--section",
            "EVIDENCE",
        ])
        .unwrap();
        if let Commands::Handle {
            cmd: HandleCmd::Read {
                handle, section, ..
            },
        } = cli.command.unwrap()
        {
            assert_eq!(handle, "agent-artifact://x");
            assert_eq!(section.as_deref(), Some("EVIDENCE"));
        } else {
            panic!("expected Handle::Read");
        }
    }

    #[test]
    fn parse_session_list_default() {
        let cli = Cli::try_parse_from(["makakoo", "session", "list"]).unwrap();
        match cli.command.unwrap() {
            Commands::Session {
                cmd: SessionCmd::List { json: false },
            } => {}
            _ => panic!("expected Session::List"),
        }
    }

    #[test]
    fn parse_session_fork_with_new_id() {
        let cli = Cli::try_parse_from([
            "makakoo", "session", "fork", "abc", "--from", "m3", "--new-id", "abc-alt",
        ])
        .unwrap();
        if let Commands::Session {
            cmd:
                SessionCmd::Fork {
                    source,
                    from,
                    new_id,
                },
        } = cli.command.unwrap()
        {
            assert_eq!(source, "abc");
            assert_eq!(from, "m3");
            assert_eq!(new_id.as_deref(), Some("abc-alt"));
        } else {
            panic!("expected Session::Fork");
        }
    }

    #[test]
    fn parse_session_label() {
        let cli =
            Cli::try_parse_from(["makakoo", "session", "label", "abc", "before-tool"]).unwrap();
        if let Commands::Session {
            cmd: SessionCmd::Label { id, name },
        } = cli.command.unwrap()
        {
            assert_eq!(id, "abc");
            assert_eq!(name, "before-tool");
        } else {
            panic!("expected Session::Label");
        }
    }

    #[test]
    fn parse_session_rewind() {
        let cli =
            Cli::try_parse_from(["makakoo", "session", "rewind", "abc", "before-tool"]).unwrap();
        if let Commands::Session {
            cmd: SessionCmd::Rewind { id, label },
        } = cli.command.unwrap()
        {
            assert_eq!(id, "abc");
            assert_eq!(label, "before-tool");
        } else {
            panic!("expected Session::Rewind");
        }
    }

    #[test]
    fn parse_session_export_html_to_file() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "session",
            "export",
            "abc",
            "--format",
            "html",
            "--out",
            "/tmp/out.html",
        ])
        .unwrap();
        if let Commands::Session {
            cmd: SessionCmd::Export { id, format, out },
        } = cli.command.unwrap()
        {
            assert_eq!(id, "abc");
            assert_eq!(format, "html");
            assert_eq!(out.unwrap().to_str(), Some("/tmp/out.html"));
        } else {
            panic!("expected Session::Export");
        }
    }

    #[test]
    fn parse_distro_install_from_file() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "distro",
            "install",
            "--from",
            "/tmp/custom.toml",
            "--dry-run",
        ])
        .unwrap();
        if let Commands::Distro {
            cmd:
                DistroCmd::Install {
                    name,
                    from,
                    yes: _,
                    dry_run,
                },
        } = cli.command.unwrap()
        {
            assert!(name.is_none());
            assert_eq!(
                from.as_deref().map(|p| p.to_str().unwrap()),
                Some("/tmp/custom.toml")
            );
            assert!(dry_run);
        } else {
            panic!("expected Distro::Install");
        }
    }

    #[test]
    fn parse_update_primary_command() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "update",
            "--dry-run",
            "--reinfect",
            "--method",
            "curl-pipe",
            "--only-kernel",
        ])
        .unwrap();
        if let Commands::Update(args) = cli.command.unwrap() {
            assert!(args.dry_run);
            assert!(args.reinfect);
            assert_eq!(args.method.as_deref(), Some("curl-pipe"));
            assert!(args.only_kernel);
            assert!(!args.only_mcp);
        } else {
            panic!("expected Update");
        }
    }

    #[test]
    fn parse_upgrade_legacy_command() {
        let cli = Cli::try_parse_from(["makakoo", "upgrade", "--dry-run"]).unwrap();
        if let Commands::Upgrade(args) = cli.command.unwrap() {
            assert!(args.dry_run);
        } else {
            panic!("expected Upgrade");
        }
    }

    // ───────────────────────── Adapter subcommand parsing ──────────────────────────

    #[test]
    fn parse_adapter_list() {
        let cli = Cli::try_parse_from(["makakoo", "adapter", "list"]).unwrap();
        match cli.command.unwrap() {
            Commands::Adapter {
                cmd:
                    AdapterCmd::List {
                        json: false,
                        include_bundled: false,
                    },
            } => {}
            _ => panic!("expected Adapter::List"),
        }
    }

    #[test]
    fn parse_adapter_list_with_flags() {
        let cli =
            Cli::try_parse_from(["makakoo", "adapter", "list", "--json", "--include-bundled"])
                .unwrap();
        if let Commands::Adapter {
            cmd:
                AdapterCmd::List {
                    json,
                    include_bundled,
                },
        } = cli.command.unwrap()
        {
            assert!(json);
            assert!(include_bundled);
        } else {
            panic!("expected Adapter::List");
        }
    }

    #[test]
    fn parse_adapter_install_bundled() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "adapter",
            "install",
            "openclaw",
            "--bundled",
            "--skip-health-check",
        ])
        .unwrap();
        if let Commands::Adapter {
            cmd:
                AdapterCmd::Install {
                    source,
                    bundled,
                    pack,
                    allow_unsigned,
                    accept_re_trust,
                    skip_health_check,
                },
        } = cli.command.unwrap()
        {
            assert_eq!(source, "openclaw");
            assert!(bundled);
            assert!(!pack);
            assert!(!allow_unsigned);
            assert!(!accept_re_trust);
            assert!(skip_health_check);
        } else {
            panic!("expected Adapter::Install");
        }
    }

    #[test]
    fn parse_adapter_install_pack() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "adapter",
            "install",
            "./adapters-core",
            "--pack",
            "--skip-health-check",
        ])
        .unwrap();
        if let Commands::Adapter {
            cmd: AdapterCmd::Install { pack, .. },
        } = cli.command.unwrap()
        {
            assert!(pack);
        } else {
            panic!("expected Adapter::Install");
        }
    }

    #[test]
    fn parse_adapter_install_allow_unsigned() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "adapter",
            "install",
            "./my-adapter",
            "--allow-unsigned",
        ])
        .unwrap();
        if let Commands::Adapter {
            cmd: AdapterCmd::Install { allow_unsigned, .. },
        } = cli.command.unwrap()
        {
            assert!(allow_unsigned);
        } else {
            panic!("expected Adapter::Install");
        }
    }

    #[test]
    fn parse_adapter_update() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "adapter",
            "update",
            "openclaw",
            "--accept-re-trust",
        ])
        .unwrap();
        if let Commands::Adapter {
            cmd:
                AdapterCmd::Update {
                    name,
                    accept_re_trust,
                },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "openclaw");
            assert!(accept_re_trust);
        } else {
            panic!("expected Adapter::Update");
        }
    }

    #[test]
    fn parse_adapter_remove_with_purge() {
        let cli =
            Cli::try_parse_from(["makakoo", "adapter", "remove", "openclaw", "--purge"]).unwrap();
        if let Commands::Adapter {
            cmd: AdapterCmd::Remove { name, purge },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "openclaw");
            assert!(purge);
        } else {
            panic!("expected Adapter::Remove");
        }
    }

    #[test]
    fn parse_adapter_enable_disable() {
        let e = Cli::try_parse_from(["makakoo", "adapter", "enable", "foo"]).unwrap();
        matches!(
            e.command.unwrap(),
            Commands::Adapter {
                cmd: AdapterCmd::Enable { .. },
            }
        );
        let d = Cli::try_parse_from(["makakoo", "adapter", "disable", "foo"]).unwrap();
        matches!(
            d.command.unwrap(),
            Commands::Adapter {
                cmd: AdapterCmd::Disable { .. },
            }
        );
    }

    #[test]
    fn parse_adapter_status_json() {
        let cli = Cli::try_parse_from(["makakoo", "adapter", "status", "--json"]).unwrap();
        if let Commands::Adapter {
            cmd: AdapterCmd::Status { json },
        } = cli.command.unwrap()
        {
            assert!(json);
        } else {
            panic!("expected Adapter::Status");
        }
    }

    #[test]
    fn parse_adapter_doctor() {
        let cli = Cli::try_parse_from(["makakoo", "adapter", "doctor", "openclaw"]).unwrap();
        if let Commands::Adapter {
            cmd: AdapterCmd::Doctor { name, json },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "openclaw");
            assert!(!json);
        } else {
            panic!("expected Adapter::Doctor");
        }
    }

    #[test]
    fn parse_adapter_search() {
        let cli = Cli::try_parse_from(["makakoo", "adapter", "search", "claw"]).unwrap();
        if let Commands::Adapter {
            cmd: AdapterCmd::Search { query },
        } = cli.command.unwrap()
        {
            assert_eq!(query, "claw");
        } else {
            panic!("expected Adapter::Search");
        }
    }

    #[test]
    fn parse_adapter_migrate_config() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "adapter",
            "migrate-config",
            "/home/me/.lope/config.json",
        ])
        .unwrap();
        if let Commands::Adapter {
            cmd: AdapterCmd::MigrateConfig { path },
        } = cli.command.unwrap()
        {
            assert_eq!(path.to_str().unwrap(), "/home/me/.lope/config.json");
        } else {
            panic!("expected Adapter::MigrateConfig");
        }
    }

    #[test]
    fn parse_adapter_export() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "adapter",
            "export",
            "openclaw",
            "--out",
            "/tmp/openclaw.tgz",
        ])
        .unwrap();
        if let Commands::Adapter {
            cmd: AdapterCmd::Export { name, out },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "openclaw");
            assert_eq!(out.unwrap().to_str().unwrap(), "/tmp/openclaw.tgz");
        } else {
            panic!("expected Adapter::Export");
        }
    }

    #[test]
    fn parse_adapter_call_with_prompt() {
        let cli = Cli::try_parse_from([
            "makakoo",
            "adapter",
            "call",
            "openclaw",
            "--prompt",
            "hello",
            "--timeout",
            "120",
            "--bundled",
        ])
        .unwrap();
        if let Commands::Adapter {
            cmd:
                AdapterCmd::Call {
                    name,
                    prompt,
                    timeout,
                    bundled,
                },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "openclaw");
            assert_eq!(prompt.as_deref(), Some("hello"));
            assert_eq!(timeout, 120);
            assert!(bundled);
        } else {
            panic!("expected Adapter::Call");
        }
    }

    #[test]
    fn parse_adapter_info_json() {
        let cli =
            Cli::try_parse_from(["makakoo", "adapter", "info", "openclaw", "--json"]).unwrap();
        if let Commands::Adapter {
            cmd: AdapterCmd::Info { name, json },
        } = cli.command.unwrap()
        {
            assert_eq!(name, "openclaw");
            assert!(json);
        } else {
            panic!("expected Adapter::Info");
        }
    }

    #[test]
    fn parse_adapter_spec() {
        let cli = Cli::try_parse_from(["makakoo", "adapter", "spec"]).unwrap();
        matches!(
            cli.command.unwrap(),
            Commands::Adapter {
                cmd: AdapterCmd::Spec,
            }
        );
    }
}
