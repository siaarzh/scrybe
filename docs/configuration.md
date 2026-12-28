# Configuration Reference

## Custom embedding response encoding

A custom entry in `config.json` under `embedding_presets` accepts `encoding_format: "float"` to request JSON number arrays. An omitted field uses the OpenAI SDK's base64 request and decoding. Explicit `"base64"` is not a supported setting. Catalog presets do not accept this field.

Custom provider setup through `scrybe init` or the MCP `init` tool probes float output and saves the returned dimensions and encoding. Migration from legacy custom endpoint environment variables also selects float. Manual preset creation uses `--encoding-format float` or `add_embedding_preset.encoding_format`.

If an endpoint ignores a float request and returns base64, embedding fails with an encoding error. A quarter-sized vector returned by SDK decoding also points to an encoding mismatch. Check the endpoint's response encoding before changing the preset's dimensions.

## Environment variables

Set them in `<DATA_DIR>/.env` or in the MCP server's `env` block in `~/.claude.json`. The shell environment or `env` block wins over the file.

They hold credentials and tuning. They do not pick the embedding model: presets in `<DATA_DIR>/config.json` do, as the next section describes.

---

## Choosing the embedding model

Each model setup is a named preset, and two slots point at presets: `code` for repositories and `text` for issues. Out of the box both use the local model. `scrybe init` sets this up for you; by hand:

```bash
echo 'SCRYBE_VOYAGE_API_KEY=pa-...' >> ~/.local/share/scrybe/.env   # Linux path; `scrybe doctor` shows yours
scrybe model preset add voyage-code --provider voyage --model voyage-code-3 --credentials '${SCRYBE_VOYAGE_API_KEY}'
scrybe model assign --code voyage-code
scrybe model switch --source-type code                             # rebuilds every code index with the new model
```

For an OpenAI-compatible endpoint scrybe has no built-in entry for (Mistral, Ollama, LM Studio and so on), use the `custom` provider with its URL and vector size:

```bash
scrybe model preset add ollama --provider custom --model nomic-embed-text \
  --base-url http://localhost:11434/v1 --dim 768 --credentials any
```

`scrybe model show` prints what is in use, and `scrybe model list` the built-in models. Full syntax: [cli-reference.md](cli-reference.md).

**Settings from older versions.** When scrybe starts on a data directory with no `config.json`, it creates one, taking the provider from `SCRYBE_CODE_EMBEDDING_API_KEY`, `_BASE_URL`, `_MODEL` and `_DIMENSIONS` (and `SCRYBE_KNOWLEDGE_EMBEDDING_*` for issues) in `<DATA_DIR>/.env`. Once the file exists, changing the URL, model or dimensions there has no effect. The older names `EMBEDDING_*`, `SCRYBE_TEXT_EMBEDDING_*`, `EMBED_BATCH_*` and the `OPENAI_API_KEY` fallback are ignored, with a warning when they are set in the environment.

---

## Storage location

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_DATA_DIR` | OS-specific (see below) | Override the directory where Scrybe stores all state: `projects.json`, LanceDB tables, daemon socket, `.env`, jobs DB, ignores. |

**Default per platform:**
- Windows: `%LOCALAPPDATA%\scrybe\scrybe`
- macOS: `~/Library/Application Support/scrybe`
- Linux: `~/.local/share/scrybe` (or `$XDG_DATA_HOME/scrybe`)

Set this before running any `scrybe` command if you want to relocate state (e.g. point at a faster SSD). All processes — CLI, daemon, MCP server — must agree on the same value.

One feature is configured by a file in this directory rather than by an environment variable: the Claude Code plugin's search guard reads `toll.json` from here. See [search-toll.md](search-toll.md).

---

## Search guard (Claude Code plugin)

The plugin's hook refuses a keyword search over an issue tracker and points the agent at semantic search instead. It is configured by `toll.json` in the data directory; these two variables exist for trying a config out and for observing what the guard decides. Full contract: [search-toll.md](search-toll.md).

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_TOLL_CONFIG` | `${DATA_DIR}/toll.json` | Read guard settings from a different file without moving `SCRYBE_DATA_DIR`, so the index the guard checks against stays put. Lets a config be tried, or several compared, without touching a working one. |
| `SCRYBE_TOLL_LOG` | unset | Append one JSON line per observed call to this path: the tool, the command, and the decision. Off unless set, and it never affects the decision. |

---

## Chunking

Controls how source files are split into chunks before embedding. Defaults are tuned for code; raise for prose-heavy sources only after measuring recall.

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_CHUNK_SIZE` | `60` | Maximum lines per chunk. |
| `SCRYBE_CHUNK_OVERLAP` | `10` | Lines of overlap between adjacent chunks. Must be `<` `SCRYBE_CHUNK_SIZE` — startup fails otherwise. |

Changes apply on the next reindex; existing chunks keep their original boundaries until rewritten.

---

## Local embedder (default)

Unless you assign another preset, scrybe runs an ONNX model inside the daemon with onnxruntime — no API key, no network call after first download.

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_MODEL_CACHE_DIR` | `${DATA_DIR}/models` | Where local model weights are stored. Override to relocate or share the cache (e.g. across CI runs). |
| `SCRYBE_MODEL_REMOTE_HOST` | `https://huggingface.co` | Where local models are downloaded from. Point it at a mirror that serves the same paths. |
| `SCRYBE_EMBED_IDLE_SECS` | `300` | Seconds without use after which the daemon unloads the local model and returns its memory. The next search or index loads it again, about half a second. `0` keeps the model loaded. |
| `SCRYBE_LOCAL_EMBED_TOKEN_BUDGET` | `1024` | Padded token slots (rows × padded length) in one forward pass of the local model. Smaller passes let a search slip in between them during indexing and lower the indexing peak. Values below the model's longest input are raised to it. Changing it shifts stored vectors very slightly. |
| `SCRYBE_ORT_ARENA` | unset | onnxruntime's memory pool for the local model. Unset: kept during each embedding call and returned after it. `0`: no pool. `1`: kept for the life of the process (a little faster, holds the peak). |
| `SCRYBE_ORT_THREADS` | `2` | Threads a local model session starts with. Indexing sets its own count from the thread budget (see `SCRYBE_INDEX_THREADS`). |

The model is downloaded on first use (~120 MB) and cached under `${DATA_DIR}/models/` (overridable via `SCRYBE_MODEL_CACHE_DIR`). Weights survive reinstalls and npx cache wipes; subsequent runs load from cache.

Search and indexing share one copy of the model. Indexing feeds it in small passes (`SCRYBE_LOCAL_EMBED_TOKEN_BUDGET`), so a search made during a large reindex waits about a second at most for its turn rather than for the whole job.

On Linux and Intel Macs the onnxruntime library ships as a file beside the scrybe binary; set `ORT_DYLIB_PATH` to use a different copy. On Windows and Apple-silicon Macs it is built into the binary.

### Choosing a local model

The catalog also offers `jinaai/jina-embeddings-v2-base-code` (768d, ~155 MB), a model trained on code. In small tests on our own repositories it found better code matches than the default.

To switch, add this preset to `embedding_presets` in `<DATA_DIR>/config.json`. The command line has no option for `max_input_tokens`, and without that limit long chunks take more memory and time than the figures below:

```json
"jina": {
  "provider": "local",
  "model": "jinaai/jina-embeddings-v2-base-code",
  "max_input_tokens": 512
}
```

Then use it for code and rebuild the code indexes:

```bash
scrybe model assign --code jina
scrybe model switch --source-type code
```

Or ask your agent to do it: the MCP tool `add_embedding_preset` accepts `max_input_tokens`. To use one model for issues too, repeat with `--text jina` and `--source-type text`.

| | `multilingual-e5-small` (default) | `jina-embeddings-v2-base-code` |
|---|---|---|
| Languages | ~100 natural languages | English and code only |
| Indexing speed | baseline | about 2.4× slower |
| Memory while searching | about the same | about the same |
| Index size on disk | baseline | about 1.6× larger |

Things to know before switching:

- **Search in English.** In a small test on issue tickets, jina found Russian tickets better than the default when the search was written in English, but much worse when the search itself was written in Russian. If you or your agents search in another language, keep the default.
- **Reindexing takes time.** Every source is rebuilt from scratch, and each source returns no results until its rebuild finishes.
- **Small evidence.** The comparisons behind this section are a few dozen searches on one set of codebases, scored by one reviewer. Treat them as a reason to try jina on your own code, not as a guarantee it will do better there.

---

## Embedding requests (hosted providers)

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_EMBED_BATCH_SIZE` | `100` | Initial ceiling for chunks per embedding request. scrybe tunes the actual size per codebase and provider, so you rarely need this. |
| `SCRYBE_EMBED_BATCH_DELAY_MS` | `0` | Delay in ms between batches. |

---

## Indexing behaviour

| Variable                       | Default | Description                                                                                                                                                          |
|--------------------------------|---------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `SCRYBE_EMBED_RETRY_DELAY_MS`  | `5000`  | Initial retry delay (ms) when the embedding API returns a 429. Doubles on each subsequent attempt (up to 5 total). Set to a lower value in test environments.        |
| `SCRYBE_INDEX_THREADS`         | adaptive | Fix the number of CPU threads the local embedding model uses for indexing. A positive integer; anything else is ignored with a warning. When unset, background indexing uses at most half the cores and a reindex you start yourself uses all of them. |
| `SCRYBE_HOST_BRAKE`            | `1`     | Set `0` to turn off host-brake pausing and thread capping everywhere. `scrybe index --no-brake` turns it off for a single run. See [daemon.md](daemon.md#background-indexing-and-the-host-brake). |
| `SCRYBE_BRAKE_PARK_RSS_MB`     | midpoint of `SCRYBE_DAEMON_MAX_RSS_MB` and `SCRYBE_DAEMON_MAX_RSS_HARD_MB` | Own RSS (MB) above which a running job parks itself so the daemon can restart and re-queue it. A value below `SCRYBE_DAEMON_MAX_RSS_MB` is raised to it; one at or above `SCRYBE_DAEMON_MAX_RSS_HARD_MB` is lowered to just under it. Parking is off when either daemon RSS ceiling is `0`. |

Ignored since 1.0: `SCRYBE_SCAN_CONCURRENCY` and `SCRYBE_EMBED_WORKER`. They are read by 0.x only.

### `.scrybeignore`

Place a `.scrybeignore` file in a repo's root directory to control which files are indexed. Uses the same syntax as `.gitignore`.

**Behaviour:**
- Patterns are additive excludes on top of `.gitignore` — exclude files that git tracks but you don't want indexed
- Negation patterns (`!path`) override both `.gitignore` and Scrybe's hardcoded skip lists (`node_modules/`, `dist/`, lock files, etc.)
- If no `.scrybeignore` exists, behaviour is unchanged

**Example `.scrybeignore`:**
```gitignore
# Don't index test fixtures
tests/fixtures/
*.generated.ts

# But DO index this gitignored build output
!dist/api-types.d.ts

# Index a specific package from node_modules (yes, really)
!node_modules/my-local-pkg/
```

---

## Hybrid search

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_HYBRID` | `true` | Set to `false` to use vector-only search (no BM25). |
| `SCRYBE_RRF_K` | `60` | RRF rank-sensitivity constant. Higher = less sensitive to rank position. |

---

## Reranking

Optional post-retrieval re-scoring through a reranking-capable HTTP provider (e.g. Voyage AI `rerank-2.5`). The local in-process reranker of 0.x was removed in 1.0: on our benchmarks it didn't improve results measurably and cost 14–30 s and over 3 GB of memory per search.

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_RERANK` | `false` | Set to `true` to enable reranking. |
| `SCRYBE_RERANK_MODEL` | `rerank-2.5` | Reranker model. Auto-detected for Voyage AI; required with `SCRYBE_RERANK_BASE_URL`. |
| `SCRYBE_RERANK_BASE_URL` | — | Reranker endpoint for non-Voyage HTTP providers. |
| `SCRYBE_RERANK_API_KEY` | — | API key for HTTP reranking. When reranking is on and this is unset, scrybe copies `SCRYBE_CODE_EMBEDDING_API_KEY` into it at startup. |
| `SCRYBE_RERANK_FETCH_MULTIPLIER` | `5` | Candidate pool = `top_k × multiplier` before reranking. |
| `SCRYBE_RERANK_BLEND_TOP3` | `0.75,0.25` | Retrieval,rerank weight blend for results at original rank ≤ 3. |
| `SCRYBE_RERANK_BLEND_TAIL` | `0.40,0.60` | Retrieval,rerank weight blend for results at original rank ≥ 11. |

With `SCRYBE_CODE_EMBEDDING_BASE_URL=https://api.voyageai.com/v1` in the environment or `.env`, `SCRYBE_RERANK=true` is enough: the endpoint and model are filled in. Otherwise also set `SCRYBE_RERANK_BASE_URL` and `SCRYBE_RERANK_MODEL`. `SCRYBE_RERANK_PROVIDER=local` is no longer supported. Position-aware blending weights the first-stage rank against the reranker score, interpolating between the top-3 and tail weights above.

---

## Daemon HTTP (MCP over HTTP)

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_DAEMON_MCP_HTTP` | unset | Set to `1` or `true` (case-insensitive, trimmed) to enable the MCP Streamable HTTP endpoint at `/mcp`. When unset, `/mcp` returns `404`. Useful for containerized or remote clients. Requires the setting to be present before daemon startup; changes in `.env` require a daemon restart. See [mcp-reference.md](mcp-reference.md#mcp-over-http) for security notes. |
| `SCRYBE_DAEMON_ALLOWED_HOSTS` | unset | Comma-separated list of hostnames to allow via the HTTP `Host` header only — it has no effect on the `Origin` header, which is refused whenever present, regardless of this setting. Hostnames only (no ports); case-insensitive; whitespace trimmed. An entry carrying a port, a colon, brackets, a slash, or a non-ASCII character is ignored with a one-time warning, so IPv6 literals cannot be allowlisted. Always includes the built-ins `localhost` and `127.0.0.1` and cannot remove them. Example: `my-proxy.internal,staging.example.com`. Lets a reverse proxy that forwards its own hostname reach the daemon. |

---

## Vector index

Above a row-count threshold, a source's vector column gets a native quantized ANN index instead of an exhaustive scan — several times faster on large tables while keeping recall at parity with an exact search (a wide search beam plus an exact re-score of the top candidates). Small tables (and anyone who disables it) stay on exact/flat search, which is already fast enough below the threshold.

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_VECTOR_INDEX` | `true` | Set to `false` to force exact search everywhere — the escape hatch if you want to bypass the index even on tables that have one. |
| `SCRYBE_VECTOR_INDEX_MIN_ROWS` | `10000` | Row-count threshold. Tables below this stay exact/flat; tables at or above it get an index built. |
| `SCRYBE_VECTOR_EF` | `600` | Search-beam width for the index (how many graph candidates are explored per query). This is the main recall lever — the default is tuned to give recall on par with an exact search; lower it only to trade recall for a little speed. Floored at `top_k × SCRYBE_VECTOR_REFINE_FACTOR`. |
| `SCRYBE_VECTOR_REFINE_FACTOR` | `10` | Over-fetch multiplier: how wide a candidate set the index hands back for an exact re-score before returning `top_k`. |
| `SCRYBE_VECTOR_INDEX_REBUILD_ROWS` | `1000` | Rows accumulated since the last index build (or 20% of the table's current row count, whichever is larger) before a rebuild is queued. |
| `SCRYBE_VECTOR_INDEX_BACKFILL_IDLE_MS` | `300000` | How long a project must be idle before the daemon checks its tables for a missing or stale vector index and builds/rebuilds one. |

**Mode selection** happens per table, automatically: **exact** below `SCRYBE_VECTOR_INDEX_MIN_ROWS`, **approximate** (index + refine) at or above it, or **force-exact everywhere** with `SCRYBE_VECTOR_INDEX=false`. Index builds and rebuilds are background, idle-triggered daemon work (see [daemon.md](daemon.md)) and are always additive — no re-embedding, no rewriting existing rows. Rows added since a table's last index build are still searched (LanceDB merges them in as an exact scan alongside the index), so freshness never depends on a rebuild having run.

---

## Ticket source authentication

Tokens for ticket sources (GitLab, GitHub, etc.) can be stored as environment variables and referenced at fetch time using the `${VAR}` syntax. Recommended naming convention:

| Token type | Recommended env var | Example |
|----------|----------|---------|
| GitLab personal access token | `SCRYBE_GITLAB_TOKEN` | `scrybe source add --token '${SCRYBE_GITLAB_TOKEN}'` |
| GitHub personal access token | `SCRYBE_GITHUB_TOKEN` | `scrybe source add --token '${SCRYBE_GITHUB_TOKEN}'` |

Any environment variable name works (`GITLAB_PAT`, `GH_TOKEN`, etc.); these are just conventions. The variable is resolved at index/validate time, not at configuration time. Unset variables fail fast with an actionable error message naming the variable.

On Linux, the daemon receives a variable referenced this way only if its name starts with `SCRYBE_`, it is listed in `SCRYBE_DAEMON_ENV_PASSTHROUGH`, it is in `<DATA_DIR>/.env`, or your saved config already referenced it when the daemon started. So with no daemon running, `scrybe source add --token '${GITLAB_PAT}'` from a terminal that has `GITLAB_PAT` set just works. If a daemon is already running, a custom name such as `GITLAB_PAT` referenced for the first time doesn't reach it (`scrybe source add` warns about this): name the variable `SCRYBE_…`, or list it in `SCRYBE_DAEMON_ENV_PASSTHROUGH` or put it in `<DATA_DIR>/.env`, then run `scrybe daemon stop`; the next scrybe call starts a daemon that has it. See [daemon.md](daemon.md#what-the-daemon-inherits-linux).

Literal tokens also work but trigger a one-time daemon-start warning — using env vars is recommended.

---

## Daemon lifecycle

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_NO_AUTO_DAEMON` | unset | Set to `1` to disable the MCP server's automatic daemon spawn. Useful if you manage the daemon manually or via a process supervisor. When set, run `scrybe daemon start` yourself. |
| `SCRYBE_DAEMON_ENV_PASSTHROUGH` | unset | Linux only. Extra environment variable names, comma or space separated, that the daemon receives from the process that starts it. Otherwise the daemon gets only scrybe's own settings, system and library basics, and the variables your scrybe config references as `${VAR}`; see [daemon.md](daemon.md#what-the-daemon-inherits-linux). Example: `GH_TOKEN` for a gh git credential helper. Takes effect the next time a daemon starts. |
| `SCRYBE_DAEMON_KEEP_ALIVE` | unset | Set to `1` to disable the grace and no-client-ever shutdown timers. The daemon stays running until manually stopped or the system shuts down. This is set automatically by OS-level autostart entries (always-on mode). |
| `SCRYBE_DAEMON_SHUTDOWN_MAX_WAIT_MS` | `1800000` | Maximum time (ms, default 30min) a graceful shutdown waits for an in-flight reindex to finish before force-exiting. The idle shutdown timers also defer while a reindex is active, so a long index started from the CLI is no longer killed mid-job. Applies only to a user-requested `daemon stop` / signal — not to the daemon's own memory-ceiling restart (see `SCRYBE_DAEMON_RESTART_DRAIN_MS`). |
| `SCRYBE_DAEMON_RESTART_DRAIN_MS` | `2000` | Maximum time (ms) the daemon waits for in-flight work to finish when it restarts itself after crossing its memory ceiling. Deliberately short so an auto-restart frees memory and becomes reachable again within seconds instead of blocking on the 30-minute graceful-shutdown drain. |
| `SCRYBE_DAEMON_CGROUP_MAX_MB` | `4096` | Kernel-enforced memory ceiling (MB) applied when the daemon is started, on Linux with a reachable systemd user session. The kernel refuses further memory at request time instead of waiting for the in-process guard to notice. Set to `0` to disable. Keep it above `SCRYBE_DAEMON_MAX_RSS_HARD_MB` so an ordinary over-budget excursion still gets a clean self-restart rather than a kernel OOM kill; a misconfigured value is auto-adjusted upward with a warning rather than blocking daemon startup. |
| `SCRYBE_PHASE_TELEMETRY` | `1` | Whether indexing writes per-phase memory and timing records to `phase-log.jsonl` in the data directory. Each record is written as its phase ends, so a job interrupted partway still leaves a trail. Set to `0` to disable. |
| `SCRYBE_PHASE_LOG_MAX_BYTES` | `16777216` | Size at which `phase-log.jsonl` rotates. |
| `SCRYBE_PHASE_LOG_BACKUPS` | `3` | How many rotated phase logs to keep. |
| `SCRYBE_DAEMON_RSS_GUARD_WATCHDOG_MS` | `120000` | How long (ms) the daemon waits after ordering a memory-ceiling self-restart before concluding it hung and forcing an exit, so a fresh daemon can take over. Values below 90000 are raised to 90000 so the watchdog can never fire on a healthy restart that is merely slow. |
| `SCRYBE_DAEMON_RSS_GUARD_WATCHDOG_MAX_MS` | `1800000` | Ceiling (ms, default 30 min) on the watchdog window above — it doubles after each consecutive failed restart, capped at this value. |
| `SCRYBE_DEBUG_INDEXER` | unset | Set to `1` to emit per-batch embedding and write events (`indexer.embed.batch`, `indexer.write.completed`) to `daemon-log.jsonl`. Use when diagnosing chunk dedup or silent re-embed issues. Scan and job-summary events are always logged regardless of this flag. |
| `SCRYBE_MCP_COLD_START_WAIT_MS` | `15000` | How long the MCP relay (`scrybe mcp`) waits for the daemon to become reachable before falling back to the offline tools (`status`, `doctor`, `init`). The wait happens lazily, the first time the tool list is actually requested — not at process startup. Set to `0` to disable the wait. Clamped to `MCP_TOOLS_LIST_WAIT_CEILING_MS` (20 seconds, down from a former 60-second ceiling); a larger value has no further effect. Useful when MCP clients request the tool list before the daemon is up (e.g. cold-boot, slow Windows binding loads). |
| `SCRYBE_MCP_LISTCHANGED_POLL_INTERVAL_MS` | `2000` | While serving the offline tools, how often (ms) the relay re-checks the daemon in the background, so a session that connects and then goes idle can still notice the daemon becoming ready without making another tool call. |
| `SCRYBE_MCP_LISTCHANGED_POLL_CEILING_MS` | `300000` | Total time (ms, default 5 minutes) the background re-check above keeps running before it gives up. This bounds, rather than guarantees, the self-upgrade: a session that stays completely idle longer than this window stops being watched in the background. It still recovers on its own the next time it makes any tool call — that call re-checks the daemon on demand — so only a session with zero further activity for the whole window is affected. |

On Linux (glibc), the daemon caps `MALLOC_ARENA_MAX=2` and `MALLOC_TRIM_THRESHOLD_=131072` in its own spawn environment unless you've already set either one — this cuts idle/retained daemon RSS after sustained vector scans, at no cost to indexing correctness. No effect on macOS or Windows. Set `MALLOC_ARENA_MAX` yourself before starting the daemon if you want a different value.

---

## Known providers

| Provider | `--provider` | Models | Reranking |
|----------|--------------|--------|-----------|
| **Local (offline, default)** | `local` | `Xenova/multilingual-e5-small` (384 dimensions), `Xenova/all-MiniLM-L6-v2` (384), `jinaai/jina-embeddings-v2-base-code` (768) | — |
| Voyage AI | `voyage` | `voyage-code-3` for code, `voyage-4` for issues (1024) and others | `rerank-2.5` |
| OpenAI | `openai` | `text-embedding-3-small` (1536), `text-embedding-3-large` (3072) | — |
| Any OpenAI-compatible endpoint | `custom` | yours; `--base-url` and `--dim` are required | — |

**Switching providers:** changing model or dimensions invalidates all existing indexed data. Scrybe detects this and returns a `dimensions_mismatch` error until the affected sources are rebuilt: `scrybe model switch --source-type code` (or `text`).
