<!-- makakoo:fragment:headroom -->
## Headroom — compress shell output before it reaches chat

- Bulky output (~40+ lines of logs, diffs, JSON, or test output): narrow first with `rg`, `grep -a`, `tail`, or `sed -n`.
- Still bulky? Pipe the narrowed output to `headroom compress` (or a local wrapper such as `hr` when one is on PATH).
- Keep the hash. Use `headroom retrieve <hash>` only when exact detail matters.
- MCP: `headroom_retrieve` and `headroom_stats` only. Never paste bulk into `headroom_compress`; the echo costs more tokens than compression saves.
- Never compress secrets, exact patches to apply, destructive confirmations, safety-critical commands, or final publish/send text.
- Keep error lines, commands, paths, hashes, versions, and IDs verbatim.
- Missing `headroom`? Run this plugin's installer (`makakoo plugin install --core tool-headroom`), then restart the CLI session.
<!-- makakoo:fragment:headroom-end -->
