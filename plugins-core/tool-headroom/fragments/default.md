<!-- makakoo:fragment:headroom -->
## Headroom — large shell output is compressed automatically

- Claude Code, Codex and Antigravity run a hook that sends shell output over 4 KB through `headroom compress`. Compressed output ends with `[headroom: N→M tokens. Exact output: headroom retrieve <hash> …]`.
- Need the exact text? Run `headroom retrieve <hash>` (kept 1 h), or re-run the command with `HEADROOM_RAW=1` in front.
- Kept exact on purpose: diffs (`git diff`/`show`, `gh pr diff`), file reads (`cat`, `sed`, `head`, `tail` …), anything that may hold a secret, and output under 4 KB.
- Other tools (MCP results, web pages, files): narrow first with `rg`/`tail`/`sed -n`, then pipe still-bulky text to `hr` or `headroom compress`.
- MCP: use `headroom_retrieve` and `headroom_stats`. Never paste bulk into `headroom_compress`; echoing it costs more tokens than it saves.
- Never compress secrets, exact patches to apply, destructive confirmations, or final publish/send text. Keep error lines, commands, paths, hashes, versions and IDs verbatim.
<!-- makakoo:fragment:headroom-end -->
