# MCP Reference

All tools are exposed via the `scrybe` MCP server. Call `list_projects` first to confirm what's indexed before searching.

## Setup tools

### `status`

Return a quick scrybe status snapshot: config present, daemon running, embedding provider/model, API key presence, and index coverage by source and branch. Lightweight, read-only — does not validate credentials. Use `doctor` for a full health check with remediation advice.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `tree` | object | | Optional per-folder coverage for one code source. Fields: `project_id` (string, required), `source_id` (string, required), `branch` (string, default: current HEAD), `depth` (integer 1–4, default `2`). |

```json
{ "tree": { "project_id": "myrepo", "source_id": "primary", "branch": "main", "depth": 3 } }
```

**Returns:**

| Field | Type | Description |
|-------|------|-------------|
| `version` | string | Scrybe version |
| `config_present` | boolean | `true` when `config.json` exists, including a malformed file |
| `daemon_running` | boolean | `true` when the daemon pidfile exists and the process is alive |
| `daemon_pid` | number \| null | Daemon PID when running |
| `daemon_port` | number \| null | Daemon HTTP port when running |
| `daemon_version` | string \| null | Daemon version reported by `/health`, or `null` when not reachable |
| `code_provider_type` | string | Embedding provider for code sources: `"local"` or `"api"` |
| `code_model` | string | Embedding model for code sources |
| `text_provider_type` | string | Embedding provider for knowledge sources: `"local"` or `"api"` |
| `text_model` | string | Embedding model for knowledge sources |
| `api_key_present` | boolean | `true` for a local code preset or when the selected code preset's credential resolves to a nonempty value. Local API endpoints may use a placeholder credential. |
| `config_error` | boolean | `true` when the configuration is malformed or its selected presets are invalid. An unset credential environment variable is reported separately. |
| `config_error_message` | string \| null | Error details when `config_error` is `true` |
| `credential_error_message` | string \| null | Credential resolution error for a selected code or text preset, without hiding its model or provider |
| `coverage` | array | One entry per source and branch — see below |
| `coverage_tree` | object \| undefined | Present only when `tree` was requested: `{ folders, missing, missing_truncated? }`, or `{ error }` when the request is invalid |

**Coverage entries.** Each entry is `{ project_id, source_id, branch, kind, state }`, where `kind` is `"code"` or `"ticket"`, plus:

| Field | Type | Description |
|-------|------|-------------|
| `state` | `"complete"` \| `"stale"` \| `"building"` \| `"paused"` \| `"interrupted"` \| `"not_indexed"` | Index coverage of that source and branch |
| `queued` | boolean | `true` when a reindex is waiting in the queue for it |
| `percent` | number | Progress of a `building` or `paused` job, 0–100 |
| `pause_reason` | `"cpu"` \| `"memory"` \| `"heat"` | Why it is paused: machine busy, low memory, or machine hot |
| `job_id` | string | The `building` or `paused` job |
| `indexed_sha` / `head_sha` | string \| null | Code only: the commit that was indexed and the branch's current commit |
| `last_indexed_at` | number \| null | Code only: when it was last indexed |
| `age_ms` | number | Age of the last successful index or fetch |

The states mean: `complete` is up to date; `stale` is behind the branch or its tickets have not been fetched recently; `building` is being indexed now (with `percent`); `paused` was paused by the host brake (with `pause_reason`); `interrupted` was part of a full build that did not finish; `not_indexed` has nothing indexed yet, so searches return nothing for it.

```json
"coverage": [
  { "project_id": "myrepo", "source_id": "primary", "branch": "main", "kind": "code", "state": "complete", "indexed_sha": "abc123", "head_sha": "abc123", "last_indexed_at": 1763000000000, "age_ms": 120000 },
  { "project_id": "myrepo", "source_id": "primary", "branch": "dev", "kind": "code", "state": "paused", "pause_reason": "cpu", "percent": 42, "job_id": "a4b8c2d1" },
  { "project_id": "myrepo", "source_id": "gitlab-issues", "branch": "*", "kind": "ticket", "state": "stale", "age_ms": 7200000 }
]
```

**Coverage tree.** With `tree`, `coverage_tree` lists per-folder counts and the files that are not indexed yet. `depth` folds deeper files into their ancestor folders. `missing` is capped at 50 paths and carries `missing_truncated: true` when more were left out. It works for code sources only.

```json
"coverage_tree": {
  "folders": [
    { "path": "src", "indexed": 120, "total": 125 },
    { "path": "src/auth", "indexed": 18, "total": 18 }
  ],
  "missing": ["src/legacy/old.ts", "src/new/not-yet-indexed.ts"],
  "missing_truncated": false
}
```

---

### `doctor`

Run a full scrybe health check and return a structured report. Covers install integrity, `DATA_DIR`, embedding provider config and auth, data integrity (schema version, LanceDB tables, `branch-tags.db`), registered project freshness, daemon status, git hooks, ticket-source token health (env-var resolution and authenticated probe), fetch-poller sync, and MCP config. Each check includes an optional `remedy` field with actionable fix instructions.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `section` | string | | Limit returned checks to a specific category. Examples: `"Daemon"`, `"Embedding Provider"`, `"Data Integrity"`. Omit to return all checks. |

**Returns:** `DoctorReport & { healthy: boolean }`

| Field | Type | Description |
|-------|------|-------------|
| `schemaVersion` | 1 | Report format version |
| `generatedAt` | string | ISO timestamp |
| `scrybeVersion` | string | Scrybe version |
| `platform` | string | Operating system, e.g. `linux / native` |
| `checks` | `CheckResult[]` | Ordered list of check results |
| `summary` | object | `{ ok, warn, fail, skip }` counts |
| `healthy` | boolean | `true` when there are no `fail`-status checks |

Each `CheckResult`:

| Field | Type | Description |
|-------|------|-------------|
| `id` | string | Stable check identifier |
| `section` | string | Category the check belongs to |
| `title` | string | Short check name |
| `status` | `"ok"` \| `"warn"` \| `"fail"` \| `"skip"` | Result |
| `message` | string | Human-readable detail |
| `remedy` | string \| undefined | Actionable fix instructions (present on `warn` and `fail` checks) |
| `data` | object \| undefined | Additional structured data |

---

### `init`

Configure scrybe embedding providers and enqueue an initial index of all registered projects. Writes `config.json` and `.env`, then submits a reindex job for every registered project and returns a `job_id` to poll with `reindex_status`. If scrybe is already configured, returns `status: "already_configured"` without overwriting unless `reconfigure: true` is passed.

**Validation is per provider.** API providers (`voyage`, `openai`, `custom`) are verified synchronously — a bad key returns `status: "validation_failed"` immediately. The `local` provider is **not** verified synchronously: its model download and load are deferred into the reindex job, so `init` returns promptly instead of blocking on a multi-MB download. Poll `reindex_status` — a cold local model first reports a `"downloading-model"` phase, and a load failure surfaces a friendly error on the job rather than a synchronous `validation_failed`.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `code_provider` | `"local"` \| `"voyage"` \| `"openai"` \| `"custom"` | ✓ | Embedding provider for code sources. `"local"` uses the bundled offline model — no API key required. |
| `code_model` | string | | Model for code sources. Defaults to the provider's recommended code model when omitted. |
| `code_api_key` | string | | API key for code provider. Required for `voyage`, `openai`, and `custom`. |
| `code_base_url` | string | custom only | API base URL (required when `code_provider = "custom"`). |
| `code_dim` | number | | Expected custom dimensions. Inferred from the float probe when omitted; a supplied mismatch is rejected. |
| `code_encoding_format` | `"float"` | | Custom providers only. Defaults to `float`; setup validates and persists this encoding. |
| `text_provider` | `"local"` \| `"voyage"` \| `"openai"` \| `"custom"` | | Provider for text/knowledge sources. Defaults to same as `code_provider`. |
| `text_model` | string | | Model for text/knowledge sources. Defaults to provider text model. |
| `text_api_key` | string | | API key for text provider. Only required when `text_provider` differs from `code_provider`. |
| `text_base_url` | string | | Base URL for custom text provider. |
| `text_dim` | number | | Expected custom text dimensions. Inferred from the float probe when omitted; a supplied mismatch is rejected. |
| `text_encoding_format` | `"float"` | | Custom providers only. Defaults to `float`; setup validates and persists this encoding. |
| `rerank_provider` | string | | Reranker provider. Must match one of the embedding providers above. |
| `rerank_model` | string | | Reranker model name (required when `rerank_provider` is set). |
| `reconfigure` | boolean | | When `true`, overwrite existing config even if already configured. Default: `false`. |

**Returns:**

| Field | Type | Description |
|-------|------|-------------|
| `ok` | boolean | `true` on success |
| `status` | `"configured"` \| `"already_configured"` \| `"validation_failed"` | Outcome |
| `job_id` | string \| undefined | Reindex job ID when projects were enqueued. Poll with `reindex_status`. |
| `indexed_projects` | string[] \| undefined | Project IDs enqueued for initial indexing |
| `validation` | object \| undefined | Validation details when `status = "validation_failed"` (fields: `errorType`, `message`) |
| `message` | string \| undefined | Human-readable description |

**Errors:**

| `error_type` / field | When |
|---|---|
| `status: "validation_failed"` with `validation.errorType: "auth"` | API key rejected by the provider (API providers only) |
| `status: "validation_failed"` with `validation.errorType: "network"` / `"dns"` / `"bad_url"` | Provider endpoint not reachable (API providers only) |
| `ok: false` with `error` string | Unexpected error (e.g. missing required field) |
| Local model failed to download/load | Not a synchronous `init` error — surfaces on the reindex job: poll `reindex_status` for a `"failed"` status with a friendly message in `error` |

---

## Deployment modes

### Stdio relay (default)

Command: `scrybe mcp`

Each MCP client starts `scrybe mcp`, a small native relay. It answers the MCP handshake itself and carries every tool call over HTTP on `127.0.0.1` to one shared daemon, which holds the index and the embedding model. If no daemon is running, the relay starts one on the first call (unless `SCRYBE_NO_AUTO_DAEMON=1`), and it finds the daemon again after a restart. While the daemon is unreachable it lists three offline tools, `status`, `doctor` and `init`, and switches to the full tool list once the daemon answers.

The relay itself takes about 2–3 MB of memory when the client starts the binary directly. A config that starts it through `npx` or the `scrybe` npm command also keeps npm's and Node's launcher processes running for the session.

**Setup:**

```bash
npm install -g scrybe-cli
scrybe daemon install   # optional: keep the daemon running at login

# MCP config (Claude Code, Cursor, Cline, etc.)
"command": "scrybe",
"args": ["mcp"]
```

Or, with no global install: `"command": "npx", "args": ["-y", "scrybe-cli@latest", "mcp"]`.

The in-process mode of earlier versions (`scrybe mcp --legacy-in-process`) was removed in 1.0.

### MCP over HTTP

The daemon can serve as a remote MCP endpoint over HTTP, useful for containerized or remote clients that cannot start the stdio relay. This mode is **off by default**; enable it with `SCRYBE_DAEMON_MCP_HTTP=1` (or `true`) in the daemon's environment or in `<DATA_DIR>/.env`. When disabled, `/mcp` answers `404 Not Found`. When enabled, it speaks the standard MCP Streamable HTTP protocol without any session management or state — each `POST` request to `/mcp` builds a fresh transport and handler, makes one JSON-RPC call, and returns the result.

**Setup:**

1. Add `SCRYBE_DAEMON_MCP_HTTP=1` to `<DATA_DIR>/.env`. Also set `SCRYBE_DAEMON_PORT=58451` there — this makes the daemon bind to that exact port with no fallback, so it never silently starts on a different port and leaves the client pointed at a dead URL. See [daemon.md](daemon.md) for how `SCRYBE_DAEMON_PORT` behaves.
2. Run `scrybe daemon install` so the daemon runs as an always-on service, or `scrybe daemon restart` if it is already installed. The daemon reads `.env` only at startup.
3. Point the client at the endpoint:

```json
{
  "type": "http",
  "url": "http://127.0.0.1:58451/mcp"
}
```

**How it works:**

- **Port:** `58451` when `SCRYBE_DAEMON_PORT` is set as above (exact, no fallback); otherwise the daemon may fall back to a different port, and the port is written to `<DATA_DIR>/daemon.pid`.
- **HTTP methods:** `POST` carries JSON-RPC 2.0 requests; `GET` and `DELETE` answer `405 Method Not Allowed`. No session IDs.
- **Response format:** Plain JSON, not SSE; one JSON-RPC response per request.
- **Stateless:** Each HTTP request is independent — there is no session resumption or server push, and the transport is discarded after the response is sent. Clients should assume each request starts fresh.
- **Tool surface:** Every MCP tool is exposed, the same set as stdio. This includes `add_source` with an unconstrained `root_path` parameter and destructive tools like `remove_project` and `gc`.
- **Host and Origin validation:** Every HTTP request is checked against the `Host` header — it must match `localhost`, `127.0.0.1`, or a name listed in `SCRYBE_DAEMON_ALLOWED_HOSTS` (comma-separated hostnames, no ports, case-insensitive). Requests carrying an `Origin` header are rejected outright, so a web page cannot read the daemon's answers or send it anything but a plain GET. A mismatched `Host` or a present `Origin` gets `403 Forbidden` and `{ "error": "forbidden" }`, and the reason is printed to the daemon's standard output (see the daemon docs for where that goes).
- **Daemon liveness:** Each HTTP request counts as a client heartbeat, so the daemon stays alive as long as traffic flows. With no traffic, the daemon will eventually idle out in on-demand mode. For always-on operation, use `scrybe daemon install` to run the daemon as a system service.

**Security — read this before enabling:**

Enabling `SCRYBE_DAEMON_MCP_HTTP` exposes every tool, including `add_source` (which can index any directory the daemon user can read) and destructive tools such as `remove_project` and `gc`. There is **no authentication inside scrybe**. The daemon binds to `127.0.0.1` only, but anything beyond the local machine **must sit behind a reverse proxy with authentication**. A reverse proxy that forwards its own public hostname in the `Host` header needs that hostname added to `SCRYBE_DAEMON_ALLOWED_HOSTS` (for example `SCRYBE_DAEMON_ALLOWED_HOSTS=my-proxy.internal`); a proxy that rewrites `Host` to `127.0.0.1` needs no configuration.

**Cold start:** An HTTP-only client cannot start the daemon itself; if the daemon is not already running, the first HTTP request fails. Use `scrybe daemon install` to set up a system service that auto-restarts on crash and runs on login.

---

## Project tools

### `list_projects`

List all registered projects and their sources, including indexing status and searchability.

No parameters.

---

### `add_project`

Register a new project container.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Unique project identifier |
| `description` | string | | Human-readable description |

---

### `update_project`

Update a project's description.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `description` | string | | New description |

---

### `remove_project`

Unregister a project and drop all its source tables (vector data deleted).

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |

---

## Model tools

Embedding configuration is managed globally via presets stored in `<DATA_DIR>/config.json`. Use these tools to add presets and assign them to slots, then call `reindex_source` (or `reindex_project`) to apply the new model to existing sources.

### `add_embedding_preset`

Add a new named embedding preset. Catalog providers (`voyage`, `openai`, `local`) derive `base_url` and dimensions from the built-in catalog — only `provider`, `model`, and optional `credentials` are needed. The `custom` provider requires explicit `base_url` and `dim`.

An existing preset name is rejected so hand-written settings are preserved.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | ✓ | Unique preset name |
| `provider` | string | ✓ | Provider key: `voyage`, `openai`, `local`, or `custom` |
| `model` | string | ✓ | Model name from the provider catalog, or a free-text model name for `custom` |
| `credentials` | string | | Literal credential value or `${ENV_VAR}` reference |
| `credentials_from` | string | | Reuse credentials from another named preset (useful for rerank presets that share an embedding key) |
| `base_url` | string | custom only | API base URL |
| `dim` | number | custom only | Embedding dimensions |
| `encoding_format` | `"float"` | | Custom providers only. Requests JSON number arrays. Omit for the SDK base64 default. |
| `prompt_template` | object | | Asymmetric `{ query, passage }` prefixes prepended before embedding (e.g. `{ "query": "query: ", "passage": "passage: " }` for e5-family models) |
| `max_input_tokens` | number | | Cap input to the model's context window (e.g. `512` for `multilingual-e5-small`); the chunker fits chunks to this budget so content is not truncated at the model boundary |

**Returns:** `{ ok: boolean, preset_name: string, error?: string }`

---

### `assign_preset`

Assign a named preset to a slot (`code`, `text`, or `rerank`). Returns `requires_reindex: true` when the new preset's `(model, dim, provider)` triple differs from the previously stamped triple on any affected source, meaning existing vectors are no longer compatible and a full reindex is needed. Returns `false` for simple preset renames that keep the same triple.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `slot` | string | ✓ | `"code"`, `"text"`, or `"rerank"` |
| `preset_name` | string | ✓ | Preset name to assign. For `slot: "rerank"`, pass `"none"` to clear the rerank assignment. |

**Returns:** `{ ok: boolean, requires_reindex: boolean, error?: string }`

---

## Source tools

### `add_source`

Add an indexable source to a project and automatically enqueue an initial reindex. Returns a `job_id` you can poll with `reindex_status` or `queue_status` — no separate `reindex_source` call is needed. If the daemon could not queue the reindex, the result has `status: "rejected"` and a `message` saying why (a full queue, or `quarantined: true` when daemon restarts kept interrupting that source); the source is still added, and `reindex_source` indexes it. Embedding configuration is set globally via `add_embedding_preset` / `assign_preset` — see [Model tools](#model-tools).

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project to add the source to |
| `source_id` | string | ✓ | Label for this source, e.g. `"code"`, `"gitlab-issues"` |
| `source_type` | string | ✓ | `"code"` or `"ticket"` |

**For `source_type: "code"`:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `root_path` | string | ✓ | Absolute path to repo root |
| `languages` | string[] | | Language hints, e.g. `["ts", "vue"]` |

**For `source_type: "ticket"` (generic fields — recommended):**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `provider` | string | | `"gitlab"` (default), `"github"` or `"forgejo"` (Forgejo and Gitea) |
| `url` | string | depends | API instance URL. Required for GitLab and Forgejo (the instance root, e.g. `https://git.example.com`); optional for GitHub (default: `https://api.github.com`). |
| `project` | string | ✓ | Provider identifier: GitLab numeric ID or path; GitHub or Forgejo `owner/repo` |
| `token` | string | ✓ | Personal access token (literal or `${VAR}` for env-referenced). Validated before saving. |

**For `source_type: "ticket"` (deprecated GitLab aliases — still accepted):**

| Parameter | Type | Description |
|-----------|------|-------------|
| `gitlab_url` | string | (deprecated) GitLab instance base URL — use `provider: "gitlab", url` instead |
| `gitlab_project_id` | string | (deprecated) GitLab project ID or path — use `project` instead |
| `gitlab_token` | string | (deprecated) GitLab token — use `token` instead (literal or `${VAR}`) |

**Token env-variable pattern:**

Tokens can be passed as a literal string or referenced from an environment variable using `${VAR}` syntax. The variable is resolved at fetch/validate time, not at configuration time. Recommended env var names:
- GitLab: `SCRYBE_GITLAB_TOKEN`
- GitHub: `SCRYBE_GITHUB_TOKEN`
- Forgejo / Gitea: `SCRYBE_FORGEJO_TOKEN` (needs the `read:issue` and `read:repository` scopes)

**Returns:** `{ ok: true, project_id, source_id, job_id, status: "queued"|"running"|"started", queue_position?, duplicate_of_pending? }`

The returned `job_id` appears in `queue_status` and `reindex_status` immediately. Poll `reindex_status` with this ID to track indexing progress.

**Errors:**

| `error_type` | When |
|---|---|
| `daemon_unavailable` | The scrybe daemon failed to start or timed out during health check. Run `scrybe doctor` to diagnose, then retry. |
| *(plain error)* | Embedding not configured (`scrybe init` required), or GitLab token validation failed. |

---

### `update_source`

Update an existing source's config. Only the fields you provide are changed — everything else stays as-is.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `source_id` | string | ✓ | Source identifier |

**For `source_type: "ticket"` sources:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `url` | string | Change the API instance base URL |
| `project` | string | Change the provider project ID or path |
| `token` | string | Rotate the personal access token (literal or `${VAR}`) |
| `gitlab_token` | string | (deprecated) Rotate GitLab token — use `token` instead |
| `gitlab_url` | string | (deprecated) Change GitLab URL — use `url` instead |
| `gitlab_project_id` | string | (deprecated) Change GitLab project — use `project` instead |

**For `source_type: "code"` sources:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `root_path` | string | Change the absolute path to repo root |
| `languages` | string[] | Change language hints |

---

### `remove_source`

Remove a source from a project and drop its vector table.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `source_id` | string | ✓ | Source identifier |

---

## Search tools

### How search works & what `score` means

By default scrybe runs **hybrid search**: for each query it fetches candidates from two retrievers in parallel — a **vector** (semantic) retriever and a **keyword** (BM25) retriever — then fuses them with Reciprocal Rank Fusion (RRF) and returns the top `top_k`.

On larger sources, the vector retriever's fetch is **approximate** rather than exhaustive: above a row-count threshold it uses a native quantized ANN index with a refine (over-fetch + exact re-score) pass, instead of scanning every row. This is a latency optimization, not a quality tradeoff — recall stays at ~99–100% versus an exhaustive scan, and reranking (when enabled) re-scores the retrieved candidates anyway. Small sources stay on exact search. See `SCRYBE_VECTOR_INDEX*` in [configuration.md](configuration.md) to tune or disable this.

**Candidate flow** (per source, `top_k = 10` example):

| Stage | Count |
|-------|-------|
| Each retriever fetches | `top_k` (10) — or `top_k × SCRYBE_RERANK_FETCH_MULTIPLIER` when reranking is on |
| Fused candidate pool | up to `2 × fetched` (minus chunks found by both retrievers) |
| Returned to you | `top_k` |

**What the `score` field means depends on the active mode:**

- **Hybrid (default):** `score` is the **RRF fusion score** — a small, rank-based number (e.g. `~0.03`). It reflects *agreement and rank position* across the two retrievers, not a raw similarity. Compare scores **within one result set** (higher = better); do not read them as a similarity percentage.
- **Reranking on** (`SCRYBE_RERANK=true`): `score` is a position-aware blend of the retrieval rank and the reranker's relevance score.
- **Vector-only** (`SCRYBE_HYBRID=false`): `score` is **true cosine similarity** (`1 − cosine_distance`), typically `~0.7–0.9` for good matches, comparable across queries. Unaffected by whether the underlying fetch was exact or approximate (ANN) — the refine pass re-scores retained candidates exactly before this value is computed.

Tuning knobs (`SCRYBE_HYBRID`, `SCRYBE_RRF_K`, `SCRYBE_RERANK*`) are documented in [configuration.md](configuration.md). For exact-name lookup without ranking, use [`lookup_symbol`](#lookup_symbol).

---

### Index note on search results

When any searched source or branch is not fully indexed, `search_code` and `search_knowledge` add a second text block that starts `Index note:`. The first block is unchanged — the usual JSON array of results. The note names each incomplete source or branch (up to four, then `and N more`) and why it may be missing results: building with a percent, paused with a reason, interrupted mid-rebuild, behind its branch, stale, or not indexed.

```
Index note: myrepo/primary@dev is building (42%); myrepo/gitlab-issues is stale (last fetch 2 h ago); results may be missing or out of date.
```

There is no second block when every searched source and branch is complete.

**Older clients.** A client that calls the private `/mcp/rpc` endpoint without the `X-Scrybe-Envelope: 1` request header gets the plain array and no envelope, so older clients keep working unchanged. The stdio server and `/mcp` always return the envelope. With the header, the result is `{ "scrybe_envelope": 1, "results": [...], "note": "..." }`, and `note` is omitted when the index is complete.

---

### `search_code`

Semantic search over indexed code sources in a project.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project to search |
| `query` | string | ✓ | Natural language search query |
| `top_k` | number | | Number of results (default: 10) |
| `branch` | string | | Branch to search (default: current HEAD of the source repo). Use `list_branches` to see indexed branches. |

**Branch name resolution.** Scrybe accepts either short names (`dev`, `feat/example`) or qualified remote-tracking refs (`origin/dev`, `origin/feat/example`). The server resolves whichever form is actually stored — both HEAD and pinned branches are indexed under their plain short names (for a pinned branch the daemon reads content from the `origin/<branch>` ref but stores the index under the logical `<branch>` label). The `origin/`-qualified form is still accepted as a back-compat fallback for any legacy label. If neither form is indexed for a source, that source returns an empty result set. Set `SCRYBE_DEBUG_SEARCH=1` on the MCP server process to emit a debug line when a branch value cannot be resolved.

**Returns:** array of `{ chunk_id, score, project_id, source_id, item_path, start_line, end_line, language, symbol_name, content, branches: string[] }`, plus an optional `Index note` text block when coverage is incomplete (see [Index note on search results](#index-note-on-search-results)).

- `source_id` — the source the chunk came from (e.g. `"primary"`).
- `item_path` — relative file path within the source root, forward slashes (e.g. `"src/auth/login.ts"`).
- `branches` — all branch names the chunk is tagged on for this (project, source), sorted master/main first then alphabetical. Returns `[]` in compat mode (`SCRYBE_SKIP_MIGRATION=1`).

---

### `search_knowledge`

Semantic search over indexed knowledge sources (GitLab issues, etc.).

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project to search |
| `query` | string | ✓ | Natural language search query |
| `top_k` | number | | Number of results (default: 10) |
| `source_id` | string | | Limit to a specific source |
| `item_types` | string[] | | Filter by item type. Known values: `"ticket"` (GitLab issue body), `"ticket_comment"` (individual issue comment). Example: `["ticket"]` returns only issue bodies; `["ticket_comment"]` returns only comments; omit to return both. |

**Returns:** array of `{ project_id, source_id, item_path, item_url, item_type, author, timestamp, content, score, state, labels, assignees, milestone, confidential }`, plus an optional `Index note` text block when coverage is incomplete (see [Index note on search results](#index-note-on-search-results)).

- `item_path` — provider slug identifying the chunk, e.g. `"issues/123"` (issue body) or `"issues/123#note_456"` (comment).
- `item_url` — deep link back to the original in the provider (ref-less).
- `item_type` — `"ticket"` (issue body) or `"ticket_comment"` (individual comment).

For `item_type: "ticket_comment"`, `author` is the commenter's username, `timestamp` is the comment's `created_at`, and `item_url` includes a `#note_{id}` anchor linking to the specific comment.

**Ticket metadata fields** (present on every result; populated for GitLab issue and comment chunks; empty/null for other item types):

| Field | Type | Description |
|-------|------|-------------|
| `state` | `string \| null` | Issue state: `"open"` or `"closed"`. `null` for non-ticket sources. |
| `labels` | `string[]` | Issue labels (e.g. `["bug", "frontend"]`). Empty array when none. |
| `assignees` | `string[]` | Assignee usernames (e.g. `["alice"]`). Empty array when none. |
| `milestone` | `{ title: string; due_date: string \| null } \| null` | Milestone title and due date, or `null` when unset. |
| `confidential` | `boolean` | `true` when the issue was marked confidential in GitLab. Note: confidential issue text flows into the local index by design — this flag lets the caller decide how to handle it. |

Comment chunks (`item_type: "ticket_comment"`) inherit the parent issue's metadata but keep their own `author` (the commenter).

**No new input arguments.** The metadata is returned passthrough for every result — there are no filter parameters for these fields. The caller reasons from the returned values directly.

**Structured errors:** When a source needs migration, search returns `{ error_type: "needs_migration", error: "...", details: { migrate_command: "scrybe migrate ..." } }` instead of results. Run the indicated command to upgrade the source.

---

### `lookup_symbol`

Deterministic exact-symbol lookup in a project's code index. Returns all chunks whose `symbol_name` matches the supplied name, without paying embedding or reranking cost. Use when you know a symbol name and need its file location, line range, and source content.

**No `score` field** — results are sorted by `(language ASC, item_path ASC, start_line ASC)`, not by relevance.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project to search |
| `symbol_name` | string | ✓ | Symbol name to look up. Must be non-empty after trimming. |
| `match` | string | | `"suffix"` (default) or `"exact"`. See match modes below. |
| `branch` | string | | Branch to scope results to. Accepts short names or `origin/` qualified refs — same resolution as `search_code`. If omitted, all indexed branches are searched. |
| `source_id` | string | | Restrict to a specific source. Omit to search all code sources. |
| `case_sensitive` | boolean | | Case-sensitive match (default `true`). Pass `false` to match case-insensitively. |
| `limit` | number | | Max results (default 50, max 200). |

**Match modes:**

| `match` | `case_sensitive` | Behaviour |
|---------|-----------------|-----------|
| `suffix` | `true` (default) | Matches `symbol_name = 'X'` OR `symbol_name LIKE '%.X'` — finds both top-level `X` and dotted forms like `User.X`. |
| `suffix` | `false` | Same as above but case-insensitive. |
| `exact` | `true` | `symbol_name = 'X'` only. `getName` does **not** match `User.getName`. |
| `exact` | `false` | `LOWER(symbol_name) = LOWER('X')` only. |

**Dotted naming.** Class methods are stored as `ClassName.methodName` (e.g. `BetaEngine.transform`). In `suffix` mode, passing `transform` returns `BetaEngine.transform` and any other dotted form. In `exact` mode, you must pass the full qualified name.

**Empty-name chunks excluded.** The `symbol_name != ''` filter always applies, which means:
- Sliding-window fallback chunks (files in unsupported languages or with parse failures) are never returned.
- Non-first sub-chunks of large declarations (those that exceeded `chunkSize`) are never returned — only the first sub-chunk, which carries the symbol name and declaration head.

**Multi-chunk declarations.** For very large declarations, `lookup_symbol` returns only the first sub-chunk. Its `start_line` / `end_line` cover the head. To read the full body, use those line numbers to read the file directly.

**Returns:** array of `{ chunk_id, project_id, source_id, item_path, start_line, end_line, language, symbol_name, content, branches: string[] }`

- No `score` field (contrast with `search_code`).
- `branches` — branch annotation, same sort order as `search_code` (master/main first).
- Returns `[]` when nothing matches — no error thrown.

**Branch name resolution.** Uses the same resolver as `search_code`. `branch="dev"` and `branch="origin/dev"` are both accepted; the server resolves whichever form is indexed for the source.

**Examples:**

```json
// Find all definitions of "alphaGreeting" (exact, any source)
{ "project_id": "myrepo", "symbol_name": "alphaGreeting", "match": "exact" }

// Find "transform" anywhere it appears (top-level or as Foo.transform)
{ "project_id": "myrepo", "symbol_name": "transform" }

// Find User.getName specifically
{ "project_id": "myrepo", "symbol_name": "User.getName", "match": "exact" }

// Case-insensitive lookup for C#-style naming
{ "project_id": "myrepo", "symbol_name": "USERSERVICE", "match": "exact", "case_sensitive": false }

// Branch-scoped lookup
{ "project_id": "myrepo", "symbol_name": "alphaFarewell", "branch": "feat/example" }
```

---

## Reindex tools

### `reindex_all`

Incrementally reindex all registered projects in the background. Returns a `job_id` to poll with `reindex_status`. Check `current_project` in the status to see which project is currently being indexed.

No parameters.

**Returns:** `{ job_id, status: "started", project_count, mode: "incremental" }`

---

### `reindex_project`

Trigger background reindexing of sources in a project. Routes through the daemon queue when the daemon is running (prevents cross-process LanceDB write conflicts). Returns a `job_id` to poll with `reindex_status`.

> **Tip:** Before triggering a reindex, call `queue_status(project_id)` to check if the daemon already has a pending or in-flight job. Polling `reindex_status` on the existing job is cheaper than submitting a duplicate.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project to reindex |
| `source_ids` | string[] | | Sources to reindex. Required when `mode` is `"full"`. Omit to reindex all sources (incremental only) |
| `mode` | string | | `"full"` or `"incremental"` (default: `"incremental"`) |
| `branch` | string | | Branch to index for code sources (default: current HEAD). Ignored for ticket sources. |

**Returns:** `{ job_id, status, project_id, mode, queue_position?, duplicate_of_pending? }`

---

### `reindex_source`

Trigger background reindexing of a single source. Routes through the daemon queue when available. Returns a `job_id` to poll.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `source_id` | string | ✓ | Source to reindex |
| `mode` | string | | `"full"` or `"incremental"` (default: `"incremental"`) |
| `branch` | string | | Branch to index for code sources (default: current HEAD). Ignored for ticket sources. |

---

### `reindex_status`

Get the status of a background reindex job. Checks the in-process job map first, then falls back to the durable SQLite job store (cross-process, survives daemon restart).

| Parameter   | Type   | Required | Description                          |
|-------------|--------|----------|--------------------------------------|
| `job_id`    | string | ✓        | Job ID returned by a reindex tool    |

**Returns:** `{ job_id, status, tasks[], current_project?, error? }`

Each entry in `tasks` has: `{ source_id, mode, status, phase, percent, files_scanned, chunks_prepared, started_at, finished_at, error }`

A job may also carry `pause_reason` (`"cpu"`, `"memory"` or `"heat"`) and `paused_at` while it is `paused`, and `files_total`, `files_done` and `chunks_embedded` as durable progress that survives a daemon restart.

`status` values: `"queued"`, `"running"`, `"paused"`, `"deferred_memory"`, `"done"`, `"failed"`, `"cancelled"`, `"interrupted"`.

- `"paused"` — indexing stopped itself because the machine is busy, low on memory, or hot; it resumes on its own. `pause_reason` says which.
- `"deferred_memory"` — the job was parked because the daemon held too much memory. The next daemon start queues it again as a new job and it picks up where it stopped.
- `"interrupted"` — the job was running when the daemon stopped or crashed. A daemon job is queued again on the next daemon start, at most twice for the same interrupted work; a job a separate CLI or MCP process ran is not. You can always rerun it yourself.

A paused job still counts as active work, so the daemon does not shut itself down for being idle while one exists.

Task `status` values: `"pending"`, `"running"`, `"done"`, `"failed"`, `"cancelled"`

**Task `phase` values** (progresses in order for local-model indexing):

| `phase` | Meaning |
|---------|---------|
| `"downloading-model"` | Local embedding model weights are being downloaded (~130 MB, one-time). `percent` is set to a 0–100 download progress value. |
| `"scanning"` | Enumerating and hashing files to find changes. |
| `"embedding"` | Generating vectors and writing chunks to the index. |
| `"done"` | Source fully indexed. |

`percent` is only populated during the `"downloading-model"` phase; it is `null` or absent in other phases. API-provider sources skip the `"downloading-model"` phase entirely.

---

### `index_ephemeral`

Index an open MR's remote branch under a throwaway `_ephemeral/` label, so it can be searched without disturbing the project's normally indexed branches. Waits for the index to finish and returns a result (unlike the other reindex tools, it returns a `job_id` to poll only when the job did not finish).

scrybe does **not** fetch the branch itself — fetch the ref first (e.g. `git fetch origin <branch>`), then call this tool. If the ref isn't resolvable locally, it fails with the same "not found locally — fetch the ref first" error `reindex_source`/`index` surface.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `branch` | string | ✓ | Already-fetched MR branch name, or a full ref (e.g. `refs/scrybe-ephemeral/mr-42`, `origin/feature-x`) |
| `source_id` | string | | Source identifier (default: `primary`) |
| `label` | string | | Override the ephemeral label (still forced under the `_ephemeral/` prefix) |

**Label rule:** defaults to `_ephemeral/mr-<branch>`. If `branch` is already a full ref (starts with `refs/` or `origin/`), it's used as the content source directly and the label is derived from its last path segment (e.g. `origin/feature-x` → `_ephemeral/mr-feature-x`). A caller-supplied `label` is always forced under the `_ephemeral/` prefix.

Never creates a `pin_branches` entry and is invisible to the fetch-poller — call `drop_ephemeral` to remove it once the MR closes.

**Returns:** `{ label, chunks_new, chunks_reused, duration_ms }` — `chunks_new` is the total chunks processed for the branch (embedded + already-existing chunks merely tagged onto it); a finer-grained `chunks_reused` split isn't tracked at this layer today, so it is currently always `0`.

If the job did not finish, the call returns `{ label, chunks_new: 0, chunks_reused: 0, duration_ms, job_id, status }` with one of these `status` values instead of the result above:

- `"paused"` — still paused when the tool's 10-minute wait ran out, with `pause_reason` (`"cpu"`, `"memory"` or `"heat"`). The job resumes on its own when the machine is free; run the call again later to get its result.
- `"deferred_memory"` — the daemon set the job aside because its memory was high, with a `message` saying so. It runs again as a new job after the daemon restarts.
- `"interrupted"` — the daemon restarted while the job ran, with a `message`.
- `"queued"` or `"running"` — the job had not finished when the 10-minute wait ran out, with a `message`; poll `reindex_status` with `job_id`.

A failed or cancelled job is reported as an error.

---

### `drop_ephemeral`

Remove an `_ephemeral/` label created by `index_ephemeral`: deletes its `branch_tags`/`branch_state`/hash-cache entries, then runs a source-scoped `gc` to reclaim the chunks that were unique to it. Chunks still shared with another indexed branch (unchanged files) are left alone.

Refuses to drop any label that isn't under the `_ephemeral/` prefix — this verb must never remove a real branch like `dev` or `master`.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `label` | string | ✓ | The `_ephemeral/...` label to drop (as returned by `index_ephemeral`) |
| `source_id` | string | | Source identifier (default: `primary`) |

**Returns:** `{ label, dropped, orphans_deleted, bytes_freed }` — `dropped` is `false` when the label was already gone (idempotent no-op success), in which case `orphans_deleted`/`bytes_freed` are `0`.

---

### `queue_status`

Check what is currently running or queued in the reindex queue. Use this before calling `reindex_project` to avoid submitting a duplicate job.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | | Filter to a specific project (omit for all projects) |

**Returns:** `{ running: [...], queued: [...], awaiting_migration: [...] }` — each `running`/`queued` entry has `job_id`, `project_id`, `source_id`, `mode`, `started_at`/`queued_at`. A paused job is listed under `running`, with `status: "paused"` and its `pause_reason`. Entries may also carry `files_total`, `files_done` and `chunks_embedded` as progress. `awaiting_migration` lists large local-embedder sources that need a manual full reindex after an embedding-config upgrade (small sources are auto-enqueued instead).

---

### `list_jobs`

List background reindex jobs from the durable SQLite store. Cross-process: shows jobs submitted by the daemon, MCP, or CLI. Does not require a `job_id`.

| Parameter | Type   | Required | Description                     |
|-----------|--------|----------|---------------------------------|
| `status`  | string |          | Filter by job status (optional) |

Accepted `status` values: `"queued"`, `"running"`, `"paused"`, `"deferred_memory"`, `"done"`, `"failed"`, `"cancelled"`, `"interrupted"`. Omit to return all jobs.

A paused job shows `status: "paused"` with `pause_reason` and `paused_at`. A job parked for memory shows `"deferred_memory"` and is queued again on the next daemon start. Jobs also carry `files_total`, `files_done` and `chunks_embedded` progress.

**Returns:** `{ jobs[], count }`

---

### `cancel_reindex`

Cancel a running reindex job, optionally targeting a single source task.

| Parameter   | Type   | Required | Description                      |
|-------------|--------|----------|----------------------------------|
| `job_id`    | string | ✓        | Job ID to cancel                 |
| `source_id` | string |          | Source task to cancel (optional) |

If `source_id` is omitted, all remaining tasks in the job are cancelled.

---

### `gc`

Run garbage collection: remove orphan chunks and compact LanceDB tables. Routes through the daemon queue when available (prevents write races with active reindex jobs). Cancels any pending auto-gc jobs in the same scope and resets idle timers.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | | Limit gc to a specific project (omit for all projects) |
| `source_id` | string | | Limit gc to a specific source within the project |

**Returns:**

```json
{
  "jobs": [
    { "job_id": "a4b8c2d1", "project_id": "scrybe", "status": "queued" }
  ],
  "message": "1 gc job(s) queued. Poll with reindex_status or run 'scrybe job list'."
}
```

When the daemon is down, runs synchronously and returns:
```json
{
  "message": "GC complete. 12 orphan(s) deleted, 3.2 MB reclaimed across 1 project(s)."
}
```

---

### `list_branches`

List branches that have been indexed for a project's sources. Useful before calling `search_code` or `reindex_source` with an explicit `branch` parameter.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `source_id` | string | | Limit to a specific source (omit for all sources) |

**Returns:** array of `{ source_id, branches: string[], full_build_incomplete: string[] }`

Non-code sources (tickets) always show `["*"]` — they are branch-agnostic — and `full_build_incomplete` is empty for them.

`full_build_incomplete` lists branches whose last full build started but has not finished, so their results may be partial until a later run completes. The branch is queued for another run on the next git-fetch poll, and the entry clears when a run of that branch finishes successfully.

---

### `list_pinned_branches`

List the pinned branches for a project's code sources.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `source_id` | string | | Limit to a specific source (omit for all sources) |

**Returns:** array of `{ source_id, pinned_branches: string[] }`

---

### `pin_branches`

Add one or more branch names to a code source's pinned list. Deduped; warns when total exceeds 20. If the daemon is running, newly-pinned branches are backfilled immediately.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `source_id` | string | ✓ | Code source to pin branches on |
| `branches` | string[] | ✓ | Branch names to add |

---

### `unpin_branches`

Remove one or more branch names from a code source's pinned list.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `source_id` | string | ✓ | Code source to unpin branches from |
| `branches` | string[] | ✓ | Branch names to remove |

---

## Private ignore tools

Per-source ignore rules stored in `DATA_DIR/ignores/<project_id>/<source_id>.gitignore`. Never committed. Applied additively on top of `.gitignore` and `.scrybeignore`.

**Important:** all three tools only work on code sources. Knowledge sources have a different ignore model (on the roadmap).

### `set_private_ignore`

Set or clear private ignore rules for a code source. Replaces the entire file content.

> To add a single pattern to existing rules: call `get_private_ignore` first, append your pattern, then call `set_private_ignore` with the concatenated content.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `source_id` | string | ✓ | Source identifier (must be a code source) |
| `content` | string | ✓ | Full new content (gitignore syntax). Empty string = delete the file. |

Returns `{ ok, path, action, hint }`:
- `action`: `"written"` / `"deleted"` / `"unchanged"`
- `hint`: exact reindex command to apply changes, e.g. `scrybe index -P myrepo -S primary --incremental`

**Example — add a pattern:**
```json
// 1. Get current rules
{ "tool": "get_private_ignore", "args": { "project_id": "myrepo", "source_id": "primary" } }
// Response: { "content": "vendor/\n", ... }

// 2. Append new pattern and save
{ "tool": "set_private_ignore", "args": { "project_id": "myrepo", "source_id": "primary", "content": "vendor/\n*.generated.ts\n" } }
// Response: { "ok": true, "action": "written", "hint": "scrybe index -P myrepo -S primary --incremental", ... }

// 3. Delete all private rules
{ "tool": "set_private_ignore", "args": { "project_id": "myrepo", "source_id": "primary", "content": "" } }
// Response: { "ok": true, "action": "deleted", ... }
```

---

### `get_private_ignore`

Read the current private ignore content for a code source.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | ✓ | Project identifier |
| `source_id` | string | ✓ | Source identifier |

Returns `{ project_id, source_id, content, path, rule_count }`. `content` is `null` if no file exists.

---

### `list_private_ignores`

Enumerate all private ignore files across all registered projects. Returns metadata only — for full content, use `get_private_ignore`.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `project_id` | string | | Limit to a specific project (omit for all) |

Returns an array of `{ project_id, source_id, path, rule_count, mtime }`. Sources with no effective rules (missing, empty, comment-only) are excluded.

---

## Error types

When a tool call fails, the response includes an `error_type` field for programmatic handling:

| `error_type` | Cause |
|-------------|-------|
| `rate_limit` | Embedding API rate limit exceeded |
| `auth` | Embedding API key missing or invalid. Check the credentials of the preset in use (`scrybe model show`) |
| `dimensions_mismatch` | Indexed data uses different embedding dimensions than the current embedder (embedding-time error) — run a full reindex |
| `table_corrupt` | The index for one or more sources is corrupt (manifest missing data files, dimensions mismatch after the fact, or unreadable schema). The `details` field includes `project_id`, `source_id`, `reasons[]`, and optional `expected_dimensions`/`actual_dimensions`. Run: `scrybe index -P <id> -S <id> --full` or `scrybe doctor --repair`. |
| `unknown_provider` | The preset in use names a provider or model scrybe doesn't know. Check `scrybe model show` |
| `no_code_sources` | Project has no indexed code sources. If it has knowledge sources, the message says to use `search_knowledge` |
| `no_knowledge_sources` | Project has no indexed knowledge sources. If it has code sources, the message says to use `search_code` |

**Invalid arguments.** Calling a tool with a missing/null required argument, a wrong-typed or out-of-enum value, or an unknown key returns a specific validation error that names the offending field — e.g. passing `project_ids` instead of `project_id` reports `unknown key 'project_ids' (did you mean 'project_id'?)`. This replaces the previous generic `internal error` for malformed calls; genuine internal faults are still reported as `internal error`. Use the field-naming message to correct the call rather than assuming the tool is unavailable.
