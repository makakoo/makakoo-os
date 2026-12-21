# Local meaning search

Install once on macOS 13.3+ (Intel or Apple silicon) or Linux (x86-64 or
ARM64, glibc). The model runs on the CPU. You do not need Ollama, Python,
an API key or a running embedding server.

```sh
makakoo embed install
makakoo embed status --json
makakoo sync --embed
makakoo search --semantic "where did we discuss travel expenses?"
```

The installer downloads [multilingual E5 small](https://huggingface.co/intfloat/multilingual-e5-small/commit/ccc66d3bcd826f577e26b9a4072cc5fe3a7ad6a3)
(int8 ONNX, about 118 MB) and its tokenizer (17 MB).
It checks each SHA-256 digest and publishes the complete directory in one
rename at `$MAKAKOO_HOME/models/multilingual-e5-small-int8/`. A repeat
install verifies existing files without network access. Allow extra space for
temporary files. Interrupted or unverified downloads are not activated.

The CLI and MCP server include the CPU version of ONNX Runtime. They do
not download or load native libraries from the model directory. If you
installed the earlier bundle, you can reuse the verified model files.

For automation, `embed install --json` emits one JSON object per line. Events
include `downloading`, `verified`, `installed`, `already_installed` and `error`.
Byte counts are per file while downloading and for the whole bundle on
completion. Check the exit code. `embed status --json` verifies the bundle
and returns one object, for example on a fresh machine:

```json
{"installed":false,"model":"multilingual-e5-small-int8","dim":384,"bytes":0}
```

## Choosing a backend

- Restart a running MCP server after installing, removing or changing the
  configuration. Clients select the backend when they are created. The first
  vector operation loads the model; subsequent requests share it.
- A nonempty `AIL_BASE_URL` or `MAKAKOO_EMBED_MODEL` selects the HTTP gateway.
  A bulk override (`MAKAKOO_BULK_EMBED_MODEL`) also keeps both clients on
  HTTP so that an alias does not accidentally split the index. Without a local
  installation the existing gateway defaults still apply. Windows and builds
  without the `local-embeddings` feature are gateway-only.
- Run `sync --embed` after switching. The first build or a model change may
  require re-embedding the entire Brain. Later top-ups respect `--embed-limit`.
  Searches use only vectors matching the active model and dimension.
- `makakoo search` without `--semantic` remains FTS5-only. Local semantic search
  and embedding need no network after installation. MCP `brain_search` combines
  keyword and vector results; pass `semantic: false` for keywords only.
  `makakoo query` and MCP `brain_query` still use the configured chat LLM for
  synthesis, which may send the question and excerpts over the network.
- `makakoo embed remove` removes the bundle, not your notes or the indexed
  vectors. Subsequent embedding requests use the gateway.

E5 uses `query: ` for questions and `passage: ` for indexed text in every
language. Input is subject to Makakoo's byte cap and the tokenizer's 512-token
limit. The vector is the L2-normalized mean of non-padding token states.
