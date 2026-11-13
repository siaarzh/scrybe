# Daemon

Scrybe can run as a persistent background process that keeps every registered project's index fresh automatically. File-system changes trigger incremental reindex within seconds; git branch switches and remote fetches are handled without any manual command.

---

## How it works

```
scrybe daemon start
        ↓
src/daemon/main.ts          ← long-running process, pidfile, signal handlers
        ↓
src/daemon/http-server.ts   ← HTTP API on 127.0.0.1:58451 (fallback port if taken/reserved)
        ↓ events
@parcel/watcher             ← FS watcher per code source (file changes → reindex)
.git/ watcher               ← HEAD / refs changes → branch-switch + commit reindex
fetch-poller                ← periodic git fetch → pinned-branch SHA delta → reindex
        ↓ jobs
src/daemon/queue.ts         ← concurrency-limited job queue (max(1, cpu/2) active)
        ↓
src/indexer.ts              ← same branch-aware indexer used by the CLI
```

The daemon is a single-process, multi-project orchestrator. It holds one LanceDB and one SQLite (`branch-tags.db`) connection and serializes writes per project. All runtime data stays in the same `DATA_DIR` as the CLI.

---

## Background indexing and the host brake

Indexing is deliberately polite: it never assumes it owns the machine. Before each embedding batch the indexer checks the host, and while another program needs the machine it holds the job as `paused` instead of competing with it. A paused job keeps its active slot and counts as active work, so the daemon does not idle out while one exists.

| Signal | Pause | Resume |
|---|---|---|
| Other programs' CPU | more than 60% of all cores, averaged over 30 seconds | below 40% of all cores, held for 60 seconds |
| Available memory | below max(1.5 GB, 10% of total RAM) | at least 1 GB above the pause level |
| CPU temperature (Linux only) | 85 °C or hotter | 75 °C or cooler |

- A pause lasts at least 30 seconds, so a brief reading cannot cause rapid flapping.
- A pause caused by CPU alone still lets one small batch through after 10 minutes, so a permanently busy machine makes progress instead of starving.
- Temperature is the hottest reading from a CPU sensor (`coretemp`, `k10temp`, `cpu_thermal`, `acpitz` or `zenpower`). Where no sensor is readable, heat never pauses anything.
- Each pause records its reason on the job: `cpu` (machine busy), `memory` (low memory) or `heat` (machine hot). `reindex_status` and `list_jobs` show `paused` with the reason, and `queue_status` lists a paused job under `running`.
- `SCRYBE_HOST_BRAKE=0` turns the whole brake off, and `scrybe index --no-brake` turns it off for one run.

**Thread budget.** Background indexing with the local model uses at most half the CPU cores, and fewer while other programs are busy. A reindex you start yourself (`scrybe index`, the `reindex_*` tools, `index_ephemeral`) starts with all cores and drops to the background budget once other programs use more than a quarter of the cores. The count changes at most once a minute and only after the new value has held. `SCRYBE_INDEX_THREADS` fixes it instead.

**Memory parking.** A running job that pushes the daemon's own memory past the parking level stops and records itself as `deferred_memory`; the daemon then restarts and re-queues the job, which resumes where it stopped. The level is `SCRYBE_BRAKE_PARK_RSS_MB`, or halfway between `SCRYBE_DAEMON_MAX_RSS_MB` and `SCRYBE_DAEMON_MAX_RSS_HARD_MB` when unset; a `SCRYBE_BRAKE_PARK_RSS_MB` below `SCRYBE_DAEMON_MAX_RSS_MB` is raised to it, so a parked job always leads to a restart, and one at or above `SCRYBE_DAEMON_MAX_RSS_HARD_MB` is lowered to just under it, so a job can park before the hard restart. Parking does not count as an interruption, so a large build can park as many times as it needs. Parking never happens in the first 10 minutes after daemon start, so every restart cycle does real work instead of looping. It is disabled when either daemon RSS ceiling is `0`. The daemon logs a `job.deferred` event when this happens.

**Restarts and re-queues.** Jobs that were `queued`, `running` or `paused` when the daemon died are marked `interrupted` at the next start, and `deferred_memory` jobs are closed the same way; the daemon's own closed jobs are then queued again in their original mode, keeping their original git ref, with one job per project, source, branch and git ref. A full run is decided per source (a whole-project full run comes back as one job per source): a source whose branch the run had already wiped comes back as an incremental run, which picks up where it stopped because a full run saves hashes per file; a source that finished in the dead run is not queued again; any other source is queued again as a full run. A whole-project full request that never started is only closed, since the daemon refuses a full run without a source. Jobs a separate `scrybe index` or MCP process was running are only closed, never re-queued, since that process may still be working on them. Work that is interrupted again and again is re-queued at most twice; after that every closed job for it is marked with a message saying so, and background requests for it are dropped for 6 hours, or until a run of the same project, source and branch finishes. The requests dropped are exactly these: the file watcher, the `.git` watcher (branch switches), the git hooks (`scrybe hook install`), the git-fetch poller, the ticket poller, the rebuild queued after an embedding model change, and any `POST /kick` that is not marked as started by a person. The daemon logs one `watcher.event` warning per piece of work per quarantine, and `POST /kick` answers `status: "rejected"` with `quarantined: true` and the id of the job that gave up. Never dropped: `scrybe index`, the `reindex_*` tools, `index_ephemeral`, `scrybe daemon refresh`, the ignore wizard's reindex, the reindex `add_source` starts and the one `init` starts. A job parked for memory does not count toward that limit. A paused job is only re-queued when the daemon restarts; while the daemon stays up, it resumes in place. A shutdown does not wait for paused jobs; they are left for the next start, which re-queues them.

**Pruning.** At start and then once a day the daemon deletes finished job records older than 7 days, always keeping the newest 1,000.

**Worker thread.** With a local embedding model, indexing inference runs in a separate worker thread instead of the daemon's main thread, so search stays responsive. The daemon starts one worker the first time it indexes and keeps it until the daemon exits. On Linux the thread runs at the lowest CPU priority (`nice` 19), set before the model loads so its inference threads inherit it; on other platforms it runs at normal priority. The priority is fixed when the worker starts: lowest unless `SCRYBE_HOST_BRAKE=0` is set for the daemon. A `--no-brake` run uses the same worker at the same priority; it lifts the pauses and the thread cap, not the worker's CPU priority. If the worker crashes, the jobs using it fail, and indexing embeds in the main thread until the daemon restarts. Search keeps its own single-thread model session. The cost: once indexing has run, the daemon holds a second copy of each local model indexing has used in memory for the rest of its life, roughly 250–700 MB per model. `SCRYBE_EMBED_WORKER=0` avoids it by running indexing in the main thread.

---

## Quick start

```bash
# Start the daemon
scrybe daemon start

# Check status (plain JSON)
scrybe daemon status

# Live terminal dashboard
scrybe daemon status --watch

# Stop gracefully
scrybe daemon stop

# Restart (stop + start)
scrybe daemon restart
```

The daemon writes a pidfile at `<DATA_DIR>/daemon.pid` containing `{pid, port, startedAt, version, dataDir, execPath}`. The port is ephemeral if `58451` is taken or reserved by the OS (Windows Hyper-V/WSL port exclusion ranges are a common cause) — clients always read the port from the pidfile.

**One daemon per data directory.** Startup is serialised, and a daemon that finds another already responsible for its data directory exits immediately rather than coming up on a second port. Port fallback still applies to daemons on genuinely separate data directories — the data directory, not the port, is what decides whether two daemons may coexist.

---

## Pinned branches

By default the daemon only keeps the current HEAD of each project fresh. To also keep specific remote branches up-to-date in the background, pin them:

```bash
# Pin branches for background indexing
scrybe branch pin --project-id cmx-ionic main dev dev-2 dev-3 beta

# List pinned branches
scrybe branch list --pinned --project-id cmx-ionic

# Remove a pin (does NOT delete existing chunks — run scrybe gc to clean up)
scrybe branch unpin --project-id cmx-ionic dev-3

# Clear all pins for a source
scrybe branch unpin --all --project-id cmx-ionic --yes
```

Pinned branches are stored in `projects.json` under each source's `pinned_branches` field. The daemon fetches only those branches (narrow refspec) and queues a reindex whenever a pinned ref advances.

**Limits:** there is no hard cap, but a warning is emitted when a source has more than 20 pinned branches (disk usage + fetch time).

**Backfill:** when you pin a branch that hasn't been indexed yet, the daemon immediately queues a full reindex of that branch. You don't need to run `scrybe index --branch` manually.

---

## Git hooks (opt-in)

Install per-project git hooks so `git commit`, `git checkout`, `git merge`, and `git rebase` instantly kick the daemon:

```bash
scrybe hook install --project-id myrepo
scrybe hook uninstall --project-id myrepo
```

Hooks use a marker-delimited block (`# >>> scrybe >>>` / `# <<< scrybe <<<`) so they're non-destructive on existing hook files. `uninstall` strips only the scrybe block.

The hook line calls the hidden `scrybe daemon kick --project-id myrepo`, which reads the pidfile port and POSTs to `/kick` as a background request. If the daemon is not running the command exits 0 silently.

---

## Autostart on login

> **Note:** `scrybe daemon install`/`uninstall` (autostart management) are not yet implemented. Planned for v0.20+ as part of the "daemon-always-on" initiative.

For now, start the daemon manually or via your OS task scheduler:

```bash
scrybe daemon start   # foreground — add to OS autostart yourself
```

### Windows

Uses `schtasks /create /sc ONLOGON /it /rl LIMITED /f`. The `/it` flag allows the task to run interactively without UAC. Falls back to `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` if `schtasks` fails.

### macOS

Writes `~/Library/LaunchAgents/com.scrybe.daemon.plist` and runs `launchctl load`. The plist includes `ThrottleInterval: 10` to prevent spin-loops on crash.

### Linux

Writes `~/.config/systemd/user/scrybe.service` and runs `systemctl --user enable --now scrybe`. No `sudo` required for user-scoped services.

---

## HTTP API reference (Contract 14)

Base URL: `http://127.0.0.1:<port>` — port discovered from `<DATA_DIR>/daemon.pid`.

All requests and responses use JSON. `/events` is SSE (`text/event-stream`). Unauthenticated on loopback only.

**Host and Origin validation:** Every request is validated against the `Host` header (hostname only; port is ignored), which must match `localhost`, `127.0.0.1`, or a name listed in `SCRYBE_DAEMON_ALLOWED_HOSTS` (comma-separated, case-insensitive; entries with a port, brackets, a slash, a colon or a non-ASCII character are ignored with a warning, so IPv6 literals cannot be allowlisted). A request that also carries an `Origin` header, any value at all, is rejected, since only a browser sends one. A rejected request gets `403 Forbidden` and response body `{ "error": "forbidden" }`, and a line with the reason (`missing-host`, `foreign-host`, or `origin-present`) and the request path is printed to the daemon's standard output. That output is visible when the daemon runs in the foreground or as an installed service (for example in `journalctl --user -u scrybe`); a daemon started on demand discards it.

### `GET /health`

```json
{ "ready": true, "version": "0.15.0", "uptimeMs": 12345, "pid": 1234 }
```

### `GET /status`

Full daemon snapshot — see `DaemonStatus` in `src/daemon/http-server.ts`.

Key fields:
- `state`: `"hot" | "cold" | "paused"`
- `projects[].currentBranch` — last resolved HEAD branch
- `projects[].watcherHealthy` / `gitWatcherHealthy`
- `queue.active`, `queue.pending`, `queue.maxConcurrent`
- `recentEvents` — last 10 `DaemonEvent` objects

### `GET /events?since=<ISO>`

SSE stream of `DaemonEvent` objects (`data: {...}\n\n`). The optional `since` query param replays buffered events (ring buffer, last 100) newer than the given ISO timestamp.

Event types: `job.started`, `job.completed`, `job.failed`, `job.cancelled`, `job.deferred`, `watcher.event`, `state.changed`, `watcher.unhealthy`, `pinned.changed`.

### `POST /kick`

Trigger an immediate reindex. Body is optional:

```json
{ "projectId": "cmx-ionic", "sourceId": "primary", "branch": "main", "mode": "incremental" }
```

All fields optional — omit `projectId` to kick all projects. Returns `{ jobs: [{jobId, projectId, sourceId, branch, status}] }`. Add `"manual": true` when a person started the request, so it is never dropped for work the daemon stopped re-queueing (see [Restarts and re-queues](#background-indexing-and-the-host-brake)). A dropped request comes back with `status: "rejected"`, `quarantined: true` and the id of the job that gave up; `status: "rejected"` without `quarantined` means the queue is full.

### `POST /pause` / `POST /resume`

Pause suspends all FS and git watchers (unsubscribes). Resume re-subscribes. Returns `{ state: "paused" }` / `{ state: "hot" }`.

### `GET /projects`

List projects with runtime info: `id`, `rootPath`, `branches`, `lastIndexed`, `watcherHealthy`.

### `POST /shutdown`

Graceful stop: closes HTTP listener, aborts in-flight jobs, flushes log, calls `closeBranchTagsDB()`, removes pidfile, exits 0. Returns `{ state: "stopping" }`.

### Pinned-branches endpoints

```
GET    /projects/:projectId/sources/:sourceId/pinned-branches
POST   /projects/:projectId/sources/:sourceId/pinned-branches
DELETE /projects/:projectId/sources/:sourceId/pinned-branches
```

**GET** — returns `{ branches: string[] }`.

**POST** body: `{ branches: string[], mode?: "add" | "set" }`. Default `mode: "add"` merges; `"set"` replaces. Returns `{ branches, added, warnings }`. Unknown remote refs accepted but listed in `warnings`. Count > 20 also produces a warning.

**DELETE** body: `{ branches: string[] }` to remove specific branches, or `?all=true` query to clear the list. Returns `{ branches, removed }`.

All three persist immediately to `projects.json` and fire a `pinned.changed` SSE event.

Error responses: `400 invalid_source_type` (non-code source), `404 project_not_found`, `404 source_not_found`.

---

## MCP transport (Contract 20)

The daemon exposes endpoints for MCP communication via two different wire formats:

- `/mcp` — **Streamable HTTP protocol (spec-compliant).** Use this for remote and containerized clients. Enabled with `SCRYBE_DAEMON_MCP_HTTP=1` (or `true`).
- `/mcp/manifest` and `/mcp/rpc` — **Internal private protocol.** Used by the stdio shim. Not intended for third-party clients.

### `POST /mcp` (Streamable HTTP)

**Enabled only when** `SCRYBE_DAEMON_MCP_HTTP` is `1` or `true`. When disabled, this endpoint returns `404`.

`/mcp` speaks the standard MCP Streamable HTTP protocol: a `POST` body is a JSON-RPC 2.0 request using the spec's own methods (`initialize`, `tools/list`, `tools/call`), and the response is a JSON-RPC 2.0 result in the spec's own shape. This is a different wire format from `/mcp/rpc` below — same tools, different request and response shapes — so a client written against `/mcp/rpc` cannot be pointed at `/mcp` without changes. `GET` and `DELETE` answer `405 Method Not Allowed`. No session IDs or SSE stream. Every request is handled by a fresh transport and MCP `Server` instance.

**Tool surface:** Every MCP tool, the same set as stdio, dispatched through the same underlying validation and error-handling path as `/mcp/rpc`. A failing tool call comes back as a normal `tools/call` result with `isError: true` and the error text, exactly as over stdio. Tools answer exactly as over stdio: the reindex tools return their `job_id` at once, while `index_ephemeral` and `drop_ephemeral` wait for their job before answering.

See the [MCP Reference](./mcp-reference.md#mcp-over-http) for security and setup notes.

### Internal: `GET /mcp/manifest` and `POST /mcp/rpc`

These are the private wire format used by the stdio shim. Third-party clients should use `/mcp` (above) instead.

#### `GET /mcp/manifest`

Returns the list of available tools and the daemon version.

**Response:**

```json
{
  "daemon_version": "0.33.0",
  "tools": [
    {
      "name": "list_projects",
      "description": "List all registered projects and their sources",
      "inputSchema": { "type": "object", "properties": {}, "required": [] }
    },
    {
      "name": "search_code",
      "description": "Semantic search over indexed code sources in a project",
      "inputSchema": {
        "type": "object",
        "properties": {
          "project_id": { "type": "string" },
          "query": { "type": "string" },
          "top_k": { "type": "number" }
        },
        "required": ["project_id", "query"]
      }
    }
  ]
}
```

**Used by:** MCP shim at `initialize` handshake to fetch the current tool surface and version. Cached per connection lifetime.

#### `POST /mcp/rpc`

Dispatch a tool call to the daemon. Request body is a JSON-RPC 2.0 request; response is JSON-RPC 2.0 result or error.

**Request:**

```json
{
  "id": "<request_id_string_or_number>",
  "method": "<tool_name>",
  "params": { "<param_name>": "<value>" }
}
```

**Response (success):**

```json
{
  "id": "<matching_request_id>",
  "result": { "<tool_result>" }
}
```

**Response (error):**

```json
{
  "id": "<matching_request_id>",
  "error": {
    "code": -32601,
    "message": "method not found: unknown_tool"
  }
}
```

**Error codes (JSON-RPC 2.0):**

| Code | Meaning |
|---|---|
| `-32600` | Invalid Request — body is not valid JSON-RPC |
| `-32601` | Method not found — tool does not exist |
| `-32602` | Invalid params — a required argument is missing/null, an argument is the wrong type or an unknown key, or the handler raised a caller-facing "not found" error. The message names the offending field (with a did-you-mean hint for unknown keys). |
| `-32603` | Internal error — genuine internal fault (handler threw a non-caller-facing error); the message is masked as `"internal error"` |

**Request ID semantics:** The `id` field echoes back in the response. MCP shim uses this to correlate async tool calls with their results.

**Optional `X-Scrybe-Client-Id` header:**

The shim sends an optional header with each `/mcp/rpc` call:

```
X-Scrybe-Client-Id: <hostname>:<pid>:<timestamp>
```

Daemon logs this for per-client tracing. Not required, but recommended for debugging multi-client scenarios (VS Code + Claude Code on the same machine).

#### Version handshake

`initialize` is answered immediately, with no daemon work at all. The version handshake happens later — the first time the tool list is actually needed (a `tools/list`, or a `tools/call` if one arrives first) — and again whenever the shim re-checks a daemon it is not currently being served by. At that point the shim:
1. Fetches `GET /mcp/manifest`
2. Compares `daemon_version` against shim's `package.json` version (SemVer)
3. Routes based on version match:

| Daemon vs shim | Shim behavior |
|---|---|
| Exact match | Full tool surface from manifest |
| MAJOR mismatch (e.g. 0.x vs 1.x) | Refuse: return degraded MCP server with single `scrybe_daemon_unavailable` tool, description front-loads `scrybe daemon restart` |
| Shim ≥ 0.34.0, daemon < 0.34.0 (lancedb upgrade boundary) | Refuse: serve the same offline 3-tool set (`status`, `doctor`, `init`) as an unavailable daemon — all three run in-process and work normally. Any other tool name returns an error whose description front-loads `scrybe daemon restart --force`. Catches users who upgraded the CLI but didn't restart a daemon still holding the old lancedb native binding. |
| MINOR or PATCH mismatch | Degrade: expose only the intersection of (shim's known tool names) ∩ (manifest tools), `console.warn` to stderr. Calls to tools missing from the intersection return MCP error `-32601 method not found` |

**Example:** Shim v0.33.0, daemon v0.32.5 (PATCH mismatch) → warn to stderr, expose tools present in both versions. On next daemon upgrade, the warn goes away.

---

## DaemonClient (Contract 15)

`src/daemon/client.ts` exports a typed TS client for use by the VS Code extension and test helpers:

```ts
import { DaemonClient } from "./src/daemon/client.js";

// Discover from pidfile
const client = DaemonClient.fromPidfile();
if (!client) { console.error("daemon not running"); process.exit(1); }

// One-shot calls
const status = await client.status();
await client.kick({ projectId: "cmx-ionic", mode: "incremental" });

// SSE stream
for await (const event of client.watchEvents()) {
  console.log(event.event, event.projectId);
}

client.close(); // abort any open SSE stream
```

---

## Environment variables (Contract 16)

| Variable | Default | Description |
|---|---|---|
| `SCRYBE_DAEMON_PORT` | `58451` | Exact HTTP port to bind (no fallback). If that port is unavailable — taken or reserved by the OS — the daemon fails to start rather than falling back. When unset, the daemon reuses its previous port from the pidfile, then the default, then an ephemeral port |
| `SCRYBE_DAEMON_PIDFILE` | `<DATA_DIR>/daemon.pid` | Override pidfile location |
| `SCRYBE_DAEMON_HOT_MS` | `60000` | HOT window duration in ms |
| `SCRYBE_DAEMON_COLD_MULTIPLIER` | `5` | Debounce multiplier in COLD state |
| `SCRYBE_DAEMON_FETCH_ACTIVE_MS` | `300000` | Fetch interval when HOT (5 min) |
| `SCRYBE_DAEMON_FETCH_IDLE_MS` | `1800000` | Fetch interval when COLD (30 min) |
| `SCRYBE_DAEMON_NO_FETCH` | — | Set to `1` to disable the fetch poller entirely |
| `SCRYBE_DAEMON_TICKET_ACTIVE_MS` | `900000` | Ticket-source poll interval when HOT (15 min) |
| `SCRYBE_DAEMON_TICKET_IDLE_MS` | `3600000` | Ticket-source poll interval when COLD (60 min) |
| `SCRYBE_DAEMON_NO_TICKET_FETCH` | — | Set to `1` to disable the ticket poller entirely |
| `SCRYBE_DAEMON_LOG_LEVEL` | `info` | `debug | info | warn | error` |
| `SCRYBE_DAEMON_FS_DEBOUNCE_MS` | `1500` | FS event debounce (HOT state) |
| `SCRYBE_DAEMON_GIT_DEBOUNCE_MS` | `300` | Git ref debounce |
| `SCRYBE_DAEMON_ENV_PASSTHROUGH` | — | Linux only. Extra variable names, comma or space separated, the daemon receives from the process that starts it. See below |

### What the daemon inherits (Linux)

On Linux the daemon no longer inherits the whole environment of the process that starts it in the background (your MCP client, a scrybe command such as `scrybe daemon up` or `scrybe source add`, or the daemon itself when it restarts). A daemon you run in the foreground with `scrybe daemon start` is your own shell process and keeps your whole environment. A background daemon keeps the names below, the variables your scrybe config references, and any names listed in `SCRYBE_DAEMON_ENV_PASSTHROUGH` (both described after the list), and drops every other one:

- scrybe's own `SCRYBE_*` settings, except the internal `SCRYBE_PRESET_*` values, which the daemon rebuilds from your config;
- process and git basics: `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LANGUAGE`, `LC_*`, `TZ`, `TMPDIR`, `TEMP`, `TMP`, `XDG_*`, `DBUS_SESSION_BUS_ADDRESS`, `SSH_AUTH_SOCK`, `SSH_ASKPASS`, `KRB5CCNAME`, `GCM_*`, and `GIT_*` except `GIT_DIR`, `GIT_WORK_TREE` and `GIT_INDEX_FILE`;
- Node, TLS and proxy settings: `NODE_*` except `NODE_AUTH_TOKEN`, `OPENSSL_*`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, `UV_THREADPOOL_SIZE`, and `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, `ALL_PROXY` in either case;
- loader settings read at start: `LD_LIBRARY_PATH`, `LD_PRELOAD`, `GLIBC_TUNABLES`, `NIX_LD`, `NIX_LD_LIBRARY_PATH`;
- library tuning: `MALLOC_*`, `LANCE_*`, `LANCEDB_*`, `HF_*`, `ORT_*`, `ONNXRUNTIME_*`, `NAPI_RS_*`, `TOKIO_*`, `RAYON_*`, `OMP_NUM_THREADS`, `RUST_LOG`, `RUST_BACKTRACE`, `RUST_LIB_BACKTRACE`, `RUST_MIN_STACK`, `UV_USE_IO_URING`, `DEBUG`;
- npm settings for the daemon's own install repair: `npm_config_*`, except names containing `auth`, `token`, `pass`, `cert` or `key`;
- `OPENAI_BASE_URL`, `OPENAI_ORG_ID`, `OPENAI_PROJECT_ID`, `OPENAI_LOG`, `ELECTRON_RUN_AS_NODE`, `CI`, `WSL_DISTRO_NAME`, `NO_UPDATE_NOTIFIER`.

Within those families, a name that looks like a credential (containing `TOKEN`, `PASSWORD`, `PASSWD`, `SECRET`, `API_KEY`, `ACCESS_KEY` or `PRIVATE_KEY`, such as `HF_TOKEN` or `GIT_TOKEN`) is dropped unless your config references it or it is listed in `SCRYBE_DAEMON_ENV_PASSTHROUGH`. `SCRYBE_*` names are always kept, so `SCRYBE_GITLAB_TOKEN` reaches the daemon. If you download a private or gated embedding model, add `HF_TOKEN` to `SCRYBE_DAEMON_ENV_PASSTHROUGH`.

`OPENAI_API_KEY` is dropped because scrybe does not read it; reference it as `${OPENAI_API_KEY}` in a preset if you use it. macOS and Windows are unchanged.

Variables your scrybe config references as `${VAR}` (embedding preset credentials in `config.json`, ticket source tokens) are kept automatically. For anything else, list the names in `SCRYBE_DAEMON_ENV_PASSTHROUGH`. For example, a gh git credential helper that reads `GH_TOKEN` needs `SCRYBE_DAEMON_ENV_PASSTHROUGH=GH_TOKEN`.

Keys in `<DATA_DIR>/.env` reach the daemon too: the ones in the families above (such as `MALLOC_ARENA_MAX` or `NODE_EXTRA_CA_CERTS`, which only work if present at start) are handed over by the process that starts it, and the daemon reads the file itself for the rest. A variable that only works when present at start and is not in those groups needs `SCRYBE_DAEMON_ENV_PASSTHROUGH`, wherever it is set.

The daemon only has the variables that existed when it started. Names starting with `SCRYBE_` (such as the suggested `SCRYBE_GITLAB_TOKEN`) are always handed over, so they never hit this. For any other name:

- **Embedding preset added through an MCP client**, referencing a variable the config did not reference before: run `scrybe daemon stop`; the next scrybe call starts a daemon that has it, as long as that call's environment (or `<DATA_DIR>/.env`) does.
- **Ticket source added through an MCP client**: its token is checked inside the daemon before the source is saved, so a daemon that lacks the variable refuses to add it, and stopping the daemon alone won't help. Rename the variable to `SCRYBE_…`, or list it in `SCRYBE_DAEMON_ENV_PASSTHROUGH`, or put the value in `<DATA_DIR>/.env`; then run `scrybe daemon stop`.
- **Ticket source added from a terminal with `scrybe source add`**: the source is saved before scrybe starts a daemon, so if none is running, the daemon it starts has the variable. If one is already running, it doesn't, and `scrybe source add` prints a warning; use one of the fixes above, then `scrybe daemon stop`.

Names already listed in `SCRYBE_DAEMON_ENV_PASSTHROUGH` when the daemon started need no restart.

When the daemon runs in a systemd user session (the memory-capped mode), its environment is handed to systemd through a private file that is deleted as soon as systemd has read it, so `systemctl --user show` and `systemctl --user cat` on its unit no longer print the values. If `$XDG_RUNTIME_DIR` is missing, relative or not writable, or its `scrybe` folder is not private to you, scrybe falls back to passing the variable names to `systemd-run`, which stores the values on the unit where those commands do print them, and logs a `daemon.spawn.env-file-fallback` warning. systemd also gives the daemon the user manager's own environment; if your login runs `dbus-update-activation-environment --systemd --all`, that is your whole session environment, and the filtering above cannot remove it.

---

## Vector index maintenance

For sources whose vector column has grown past the row-count threshold, the daemon builds a native ANN index in the background once the project has gone idle, and later triggers a rebuild the same way once enough new or changed rows have landed since the last build. Both are additive (no re-embedding, no rewriting existing data) and non-blocking — search stays correct throughout: rows that haven't made it into an index yet are still scanned exactly alongside it, so nothing becomes unsearchable while a build is pending. Tuning knobs (enable/disable, row threshold, refine factor, rebuild threshold, idle wait): [configuration.md](configuration.md#vector-index).

---

## JSONL log (Contract 18)

The daemon appends every job lifecycle event to `<DATA_DIR>/daemon-log.jsonl`. Each line is a `DaemonEvent` JSON object (same shape as `/events` SSE). The file rotates at 10 MB; up to 2 archives are kept (`daemon-log.1.jsonl.gz`, `daemon-log.2.jsonl.gz`).

External consumers (tray apps, log shippers) can tail this file instead of subscribing to SSE.

---

## Troubleshooting

**Daemon won't start — "already running" but no process:**
The pidfile is stale (process died without cleanup, e.g. SIGKILL). Remove it manually:
```bash
rm "$(node dist/index.js status --project-id any 2>/dev/null | grep dataDir | ...)"
# or just delete <DATA_DIR>/daemon.pid directly
```
On the next `scrybe daemon start`, a stale pidfile is detected (PID not alive + `/health` fails) and cleaned up automatically.

**Search not updating after file change:**
- Check `scrybe daemon status` — `watcherHealthy` should be `true` for the project.
- If `false`, the watcher hit its retry cap. Restart the daemon: `scrybe daemon restart`.
- Verify `@parcel/watcher` has permission to watch the directory (antivirus / OneDrive on Windows can interfere).

**Pinned branch not being indexed:**
- Confirm `scrybe branch list --pinned --project-id <id>` shows the branch.
- Check that a remote named `origin` exists: `git remote -v` in the project root.
- Run `git fetch origin` manually once to establish credentials (the daemon's fetch poller uses whatever credential helper is configured).
- Check daemon logs: `tail <DATA_DIR>/daemon-log.jsonl | jq .` for `warn` entries on the branch.

**High CPU after a large commit:**
Normal — the daemon is indexing. `scrybe daemon status` shows `queue.active`. CPU drops to < 1% once the queue drains.

**Windows: cmd window flashes on login:**
The `schtasks /it` flag should suppress this. If it still flashes, the fallback `HKCU\Run` entry spawns a visible window. File a bug or switch to the `launchd` approach on WSL.

---

## Data flow: file change → search hit

```
File saved in editor
    → @parcel/watcher emits "update" event for rootPath
    → daemon debounces 1500 ms (HOT) / 7500 ms (COLD)
    → coalesces dirty paths into a Set
    → enqueues incremental reindex job
    → indexer: hash changed files → chunker → embedder → LanceDB upsert + branch-tag
    → search_code / scrybe search now returns new content
```

Typical latency: **< 5 s** from file save to searchable in HOT state.

---

## Data flow: branch switch → search hit

```
git checkout <branch>
    → @parcel/watcher emits change on .git/HEAD (and refs/**)
    → daemon debounces 300 ms (SCRYBE_DAEMON_GIT_DEBOUNCE_MS)
    → resolveBranchForPath() reads new HEAD; branchChanged=true
    → enqueues incremental reindex job for the project (mode: "incremental")
    → indexer: hash scan vs. branch's hash file → embed only changed chunks
    → search_code / scrybe search now returns content for the new branch
```

Trigger latency is **~300 ms** from the checkout completing to the job being enqueued. End-to-end time to searchable depends on the indexer step:

- **Branch indexed before** — hash scan finds no deltas, fast path completes in seconds.
- **First time on this branch** — only chunks differing from previously indexed branches are re-embedded (content-addressed IDs dedup the rest); typically still well under a minute on a feature branch.

Watch it live with `scrybe daemon status --watch` — a checkout shows up as a `watcher.event` with `branchChanged: true`, followed by `job.started` / `job.completed`.

The same path also fires on a new commit on the current branch (`branchChanged: false`); rapid commits are coalesced into a single enqueue by the 300 ms debounce.

---

## Architecture notes for VS Code extension

- **Spawn pattern:** extension should spawn `scrybe daemon start` detached (`stdio: "ignore"`, `unref()`). Daemon survives VS Code close.
- **Port discovery:** read `<DATA_DIR>/daemon.pid` for the port. Do not fall back to the `SCRYBE_DAEMON_PORT` env var — the daemon may not be bound to it (fallback ports, or a reserved-port failure).
- **Focus ping:** POST `/kick` (no body) when the VS Code window gains focus to extend the HOT window.
- **Health check on activation:** if `/health` fails, start the daemon.
- **MCP config:** extension auto-writes `~/.claude.json` `mcpServers.scrybe` entry on first activation.

Cross-stub contracts 14–19 (HTTP surface, DaemonClient, env vars, test helpers, JSONL log, install scripts) are frozen as of v0.15.0 — additions are allowed, field renames/removals require an API version bump.

**Exception (#102):** the `Access-Control-Allow-Origin: *` response header was removed, and any request carrying an `Origin` header is now refused outright. That is a removal under Contract 14, but it did not get a version bump: the header only ever mattered to a browser reading the response across origins, browsers are now rejected before a response is built at all, and no consumer in this repository ever read that header.
