# CLI Reference

All commands run via `scrybe <command> [options]`.

---

## Setup commands

### `init`

Interactive first-run wizard. Defaults to a **local offline embedder** (no API key or signup required). External providers (Voyage AI, OpenAI, Mistral) are accessible via "Use an external provider?" at the first prompt.

Guides through: provider setup → repo discovery → `.scrybeignore` generation → MCP auto-registration (Claude Code and Cursor) → optional initial index. Re-running on an already-configured machine short-circuits completed steps.

| Flag | Description |
|------|-------------|
| `--register-only` | Register repos and write MCP config, but skip the initial index (CI/scripting) |

```bash
scrybe init
scrybe init --register-only
```

Config is written to `<DATA_DIR>/.env` and picked up automatically on subsequent runs. Local embedder: writes `SCRYBE_LOCAL_EMBEDDER` + `SCRYBE_CODE_EMBEDDING_DIMENSIONS`. External provider: writes `SCRYBE_CODE_EMBEDDING_BASE_URL`, `SCRYBE_CODE_EMBEDDING_MODEL`, `SCRYBE_CODE_EMBEDDING_DIMENSIONS`, `SCRYBE_CODE_EMBEDDING_API_KEY`.

MCP auto-registration detects and offers to update: **Claude Code** (`~/.claude.json`), **Cursor** (`~/.cursor/mcp.json`), **Codex** (`~/.codex/config.toml`), **Cline** and **Roo Code** (VS Code globalStorage paths).

---

### `doctor`

One-shot diagnostics. Checks: install integrity (the onnxruntime library beside the binary, where the platform ships one), DATA_DIR, npm global-install dir writability (POSIX), provider config and auth (live test embedding), embedding dimensions match, schema version, projects.json integrity, LanceDB directory, branch-tags.db, per-source last-indexed and chunk count, daemon pidfile and HTTP health, always-on install state (skip-level recommendation when not installed), git hook presence, ticket-source token health (env-var resolution and authenticated probe), reserved TCP port ranges (Windows), and MCP configuration for Claude Code and Cursor.

| Flag | Description |
|------|-------------|
| `--json` | Output a stable `DoctorReport` JSON object (schemaVersion: 1) for machine consumption |
| `--strict` | Exit code 1 on warnings as well as failures |
| `--repair` | Scans all indexed sources for corruption and offers to rebuild them interactively (estimated token cost shown before confirmation). If the onnxruntime library is missing it stops and prints the reinstall command instead. |

```bash
scrybe doctor
scrybe doctor --json
scrybe doctor --strict
scrybe doctor --repair
```

Exit codes: 0 = all ok, 1 = any failure (or any warning with `--strict`).

#### Reserved TCP port row (Windows only)

Hyper-V and WSL reserve blocks of TCP ports at boot, and the blocks change on each boot. `doctor` reads them live and reports when a port the daemon wants sits inside one.

| Row ID | Typical status | Meaning |
|--------|---------------|---------|
| `env.reserved_ports` | `ok` / `warn` / `skip` | `warn` = a candidate port is reserved. Without `SCRYBE_DAEMON_PORT` the daemon binds another port and carries on; with it set, the daemon fails to start, because that variable pins the port exactly. `warn` also covers a value that is not a usable port at all. `skip` = `netsh` was missing, timed out, or printed something unrecognised. |

#### Windows AV check rows (Windows only)

On Windows, `scrybe doctor` also queries registered AV products and Defender state. These rows appear in `checks[]` only on Windows (zero rows on macOS / Linux):

| Row ID | Typical status | Meaning |
|--------|---------------|---------|
| `env.windows_av.defender` | `ok` / `warn` / `skip` | Defender active and DATA_DIR exclusion state. `warn` = Defender scanning DATA_DIR (exclusion missing). `skip` = Defender disabled or not primary. |
| `env.windows_av.mbam` | `warn` / `ok` / `skip` | Malwarebytes detected. `warn` = present but allow-list unverifiable (no MBAM API). Downgrade to `ok` by setting `SCRYBE_DOCTOR_AV_MBAM_VERIFIED=1`. |
| `env.windows_av.no_active_av` | `ok` | Defender disabled and no other AV active — informational only. |
| `env.windows_av.repos_tip` | `ok` | Informational tip about AV scanning indexed repo paths. Only emitted when at least one of the above rows is `warn`. |

See [README #windows-av](../README.md#windows-av) for remediation steps (Defender exclusion snippet, MBAM allow-list walkthrough).

#### npm prefix writability (POSIX)

On macOS and Linux, `scrybe doctor` checks whether the directory that would receive global npm installs (`<npm config get prefix>/lib/node_modules`) is writable by the current user:

| Row ID | Typical status | Meaning |
|--------|---------------|---------|
| `env.npm_prefix_writable` | `ok` / `warn` / `skip` | `warn` = global install dir not writable (e.g. `/usr/lib/node_modules` on a system-managed Node from apt/yum). The remedy points at the canonical `~/.npm-global` prefix workaround. `skip` = `npm` not on PATH or Windows (ACL semantics differ). |

#### Install integrity

On Linux and Intel Macs the onnxruntime library ships as a file beside the scrybe binary; on Windows and Apple-silicon Macs it is built in.

| Row ID | Typical status | Meaning |
|--------|---------------|---------|
| `env.install_integrity` | `ok` / `warn` | `warn` = the onnxruntime library expected beside the binary is missing, so local embedding will fail. The remedy is to reinstall (`npm install -g scrybe-cli`) or to set `ORT_DYLIB_PATH` to an onnxruntime library. |
| `env.node_version` | `skip` | Always skipped: the native build doesn't run on Node.js. |

---

#### HEALTH column states

The `scrybe status` HEALTH column shows one of:

| State | Meaning |
|-------|---------|
| `Healthy` | Table is intact and ready for search |
| `Migrate (chunk-id)` | Table was indexed by an older version with a different chunk-ID scheme — run `scrybe migrate --all` |
| `Bloated *` | Table has more Lance versions than the compaction threshold — run `scrybe gc` |
| `Corrupt * (manifest)` | Active manifest references missing data files — run `scrybe index -P <id> -S <id> --full` or `scrybe doctor --repair` |
| `Corrupt * (dim)` | Table was indexed with a different embedding dimension than the current config — run `scrybe index -P <id> -S <id> --full` or `scrybe doctor --repair` |
| `Corrupt * (schema)` | Table schema cannot be read — run `scrybe index -P <id> -S <id> --full` or `scrybe doctor --repair` |

---

### `migrate`

Upgrade indexed sources from an old chunk-ID scheme to the current one. Required after upgrading from a version prior to v0.31.0.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | | Limit to a specific project |
| `--source-id <id>` | | Limit to a specific source |
| `--all` | | Migrate all sources that need migration |
| `--yes` | | Skip the confirmation prompt |

```bash
scrybe migrate --all
scrybe migrate --project-id myrepo --source-id gitlab-issues
scrybe doctor --repair   # also handles pending migrations
```

When a source needs migration, `scrybe status` shows `Migrate (chunk-id)` in the HEALTH column and search returns `error_type: "needs_migration"` with the exact command to run.

---

### Default (zero-config)

When run with no subcommand in a git repository:

- **No flags** — prints a hint to run `scrybe init` or `scrybe --auto`.
- **`--auto`** — registers the current directory as a project (id = directory basename) and runs an incremental index. Requires an interactive TTY.

```bash
# In an unregistered git repo:
scrybe --auto
```

---

### `ignore`

Edit per-source private ignore rules. Rules are stored in `DATA_DIR/ignores/<project_id>/<source_id>.gitignore` and are **never committed** to the repo. Applied additively on top of `.gitignore` and committed `.scrybeignore`.

```bash
scrybe ignore                            # interactive wizard
scrybe ignore edit                       # same (alias)
scrybe ignore list [-P <id>] [--json]    # non-interactive — list all private ignore files (stdout)
scrybe ignore get -P <id> -S <id> [--json]  # non-interactive — print one file's content (stdout)
```

**Non-interactive subcommands** (added v0.31.4):

- `ignore list` — enumerates per-source private ignore files across registered projects. Skips sources with no rules. Use `-P, --project-id <id>` to limit to a single project. `--json` returns `[{ project_id, source_id, path, rule_count, mtime }]`. Default human format prints one entry per project/source with rule count and mtime.
- `ignore get` — prints the file content to stdout. `--json` returns `{ project_id, source_id, content, path, rule_count }` with `content: null` if the file doesn't exist. Default human format writes the raw file content to stdout (or `# No private ignore file …` if missing). Useful for scripts and LLM agents that need read-only access without invoking the editor.

**Wizard flow:**

1. Auto-detects the project from the current working directory (still asks to confirm)
2. If the project has more than one code source, asks which source to edit
3. Opens `$VISUAL` → `$EDITOR` → `notepad.exe` (Windows) / `open -t` (macOS) / `nano` (Linux) on the file
4. After closing the editor, prompts: *"Reindex now? [Y/n]"* — default Yes, enqueues an incremental reindex via the daemon

**New file template:** when no file exists yet, a header comment block is created with syntax examples before the editor opens.

**Rule layering order:**
1. Built-in skip rules (`node_modules`, `.git`, etc.)
2. `.gitignore` (working tree)
3. Committed `.scrybeignore` (working tree)
4. Private ignore (DATA_DIR)

> **Note:** `$EDITOR` / `$VISUAL` not set on Windows? The wizard falls back to `notepad.exe` automatically.

---

## Project commands

### `project add`

Register a new project container. Sources are added separately with `source add`.

| Flag | Required | Description |
|------|----------|-------------|
| `--id <id>` | ✓ | Unique project identifier |
| `--desc <text>` | | Human-readable description |

```bash
scrybe project add --id myrepo --desc "My frontend"
```

---

### `project update`

Update a project's description.

| Flag | Required | Description |
|------|----------|-------------|
| `--id <id>` | ✓ | Project identifier |
| `--desc <text>` | | New description |

---

### `project remove`

Unregister a project and drop all its source tables (vector data deleted).

| Flag | Required | Description |
|------|----------|-------------|
| `--id <id>` | ✓ | Project identifier |

---

### `project list`

List all registered projects and their sources, including indexing status and searchability.

No flags.

---

### `status`

Without `--project-id`: shows a unified health layout — daemon state, version, DATA_DIR, a registry summary (chunk count + last indexed per source, truncated to 5 by default), and a Coverage section with one line per source and branch.

With `--project-id`: prints full project JSON (sources, table names, last indexed timestamps, `branches_indexed`, `coverage`) and the data directory path.

`--tree` prints per-folder indexed/total file counts and the files that are not indexed yet, for one code source. It takes `<project_id>:<source_id>`; use `--branch` to pick a branch (default: current HEAD) and `--depth` to fold deeper files into their ancestor folders (default 2, max 4). The `missing` list is capped at 50 paths; `missing_truncated` in JSON output marks that more were left out.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | — | Single-project JSON mode (legacy) |
| `--json` | — | Machine-readable output (`schemaVersion: 1`) |
| `--projects` | — | Hide daemon section, show only project registry |
| `--all` | — | Show all projects (no truncation to 5) |
| `--watch` | — | Live Ink dashboard (requires daemon) |
| `--tree <project:source>` | — | Per-folder coverage for one code source |
| `--branch <name>` | — | Branch for `--tree` (default: current HEAD) |
| `--depth <number>` | — | Folder depth for `--tree` (default: 2, max: 4) |

```bash
scrybe status
scrybe status --json
scrybe status --all
scrybe status --project-id cmx-core
scrybe status --tree cmx-core:primary --depth 3
scrybe status --tree cmx-core:primary --branch dev --json
```

**JSON shape (`--json`):**

```json
{
  "schemaVersion": 1,
  "scrybeVersion": "0.22.0",
  "dataDir": { "path": "...", "sizeBytes": 888888888 },
  "daemon": {
    "running": true, "pid": 47231, "uptimeMs": 187200, "activeJobs": 0,
    "clientCount": 1, "mode": "on-demand", "gracePeriodRemainingMs": null
  },
  "projects": [
    { "id": "cmx-core", "sources": [{ "sourceId": "primary", "chunks": 12847, "lastIndexed": "..." }] }
  ],
  "coverage": [
    { "project_id": "cmx-core", "source_id": "primary", "branch": "main", "kind": "code", "state": "complete", "indexed_sha": "abc123", "head_sha": "abc123", "last_indexed_at": 1763000000000, "age_ms": 120000 },
    { "project_id": "cmx-core", "source_id": "primary", "branch": "dev", "kind": "code", "state": "paused", "pause_reason": "memory", "percent": 61, "job_id": "a4b8c2d1" },
    { "project_id": "cmx-core", "source_id": "gitlab-issues", "branch": "*", "kind": "ticket", "state": "stale", "age_ms": 7200000 }
  ]
}
```

`coverage` has one entry per source and branch: `state` is `"complete"`, `"stale"`, `"building"` (with `percent`), `"paused"` (with `pause_reason`), `"interrupted"` or `"not_indexed"`. An entry may also carry `queued` when a reindex is waiting. When `--tree` is used, the JSON gains a `coverage_tree` object with `folders`, `missing` and optional `missing_truncated`.

`mode` is `"on-demand"` (daemon shuts down after agents disconnect) or `"always-on"` (running via OS autostart with `SCRYBE_DAEMON_KEEP_ALIVE=1`). `gracePeriodRemainingMs` is `null` unless the daemon is in the idle grace window counting down to shutdown.

---

### `uninstall`

Completely reverses everything scrybe writes outside the binary: stops the daemon, removes its OS autostart entry (if installed), removes its MCP entry from all detected AI client configs, strips scrybe blocks from registered git hooks, and deletes DATA_DIR. Creates a timestamped backup (`.scrybe-backup-<epoch>`) for every user file before modifying it. Shows the full action plan before executing.

| Flag | Required | Description |
|------|----------|-------------|
| `--dry-run` | — | Show plan and exit without making any changes |
| `--yes` | — | Skip confirmation prompt (for CI/scripting) |

```bash
scrybe uninstall --dry-run   # preview
scrybe uninstall             # interactive
scrybe uninstall --yes       # non-interactive
```

**Exit codes:** `0` = success, `1` = partial failure (best-effort), `2` = preflight rejected (nothing done), `130` = user cancelled.

After running `scrybe uninstall`, remove the CLI binary with:

```bash
npm uninstall -g scrybe-cli
```

---

## Model commands

### `scrybe model`

Manage embedding model presets and assignments. Presets are named configurations stored in `<DATA_DIR>/config.json`. Two slots are always assigned: `code` (used by code sources) and `text` (used by ticket / knowledge sources). An optional `rerank` slot enables result reranking when your provider supports it.

---

#### `scrybe model list`

Show all providers and models in the built-in catalog.

```bash
scrybe model list
```

Sample output:

```
Provider            Model                           Dim   Profile Notes
----------------------------------------------------------------------
Voyage AI           voyage-code-3                   1024  code
                    voyage-3                        1024  text
                    voyage-3-large                  1024  text
                    rerank-2.5                      -     rerank
                    rerank-2                        -     rerank
OpenAI              text-embedding-3-small          1536  text    configurable dim
                    text-embedding-3-large          3072  text    configurable dim
Local (in-process)  Xenova/multilingual-e5-small    384   text
                    Xenova/all-MiniLM-L6-v2         384   text
                    jinaai/jina-embeddings-v2-base-code  768  code
Custom (OpenAI-...) (user-defined)                  -     -       base_url + dim required
```

---

#### `scrybe model show`

Print the current assignments and resolved configuration. Credential values are masked as `${VAR}` (for env-var references) or `<set>` / `<unset>`.

```bash
scrybe model show
```

---

#### `scrybe model preset add <name>`

Add a new embedding preset to `config.json`.

An existing preset name is rejected. To change a preset, edit its `config.json` entry, or add a new preset and assign it.

| Flag | Required | Description |
|------|----------|-------------|
| `--provider <key>` | ✓ | Provider: `voyage`, `openai`, `local`, or `custom` |
| `--model <model>` | ✓ | Model name from the catalog (or a free-text model name for `custom`) |
| `--credentials <ref>` | | Literal credential value or `${ENV_VAR}` reference |
| `--credentials-from <preset>` | | Reuse credentials from another named preset |
| `--base-url <url>` | custom only | API base URL (required for `custom` provider) |
| `--dim <n>` | custom only | Embedding dimensions (required for `custom` provider) |
| `--encoding-format <format>` | | Custom providers only. Accepts `float` to request JSON number arrays. Omit for the SDK base64 default. |

```bash
# Catalog provider
scrybe model preset add voyage-code \
  --provider voyage \
  --model voyage-code-3 \
  --credentials '${SCRYBE_VOYAGE_API_KEY}'

# Custom OpenAI-compatible provider
scrybe model preset add together-bert \
  --provider custom \
  --model togethercomputer/m2-bert-80M-8k-retrieval \
  --base-url https://api.together.xyz/v1 \
  --dim 768 \
  --credentials '${SCRYBE_TOGETHER_API_KEY}'
```

---

#### `scrybe model preset rm <name>`

Remove a preset from `config.json`. Refuses if the preset is currently assigned to a slot or referenced via `credentials_from` by another preset.

```bash
scrybe model preset rm old-voyage-preset
```

---

#### `scrybe model assign`

Set the active preset for one or more slots. Validates catalog profile compatibility before writing.

| Flag | Description |
|------|-------------|
| `--code <preset>` | Preset name to assign to the code embedding slot |
| `--text <preset>` | Preset name to assign to the text embedding slot |
| `--rerank <preset\|none>` | Reranker preset name, or `none` to clear the rerank slot |

```bash
scrybe model assign --code voyage-code
scrybe model assign --text local-default
scrybe model assign --rerank none
```

---

#### `scrybe model switch`

Drop and fully reindex all sources of the given type using the currently assigned preset. Prints a token-cost estimate before asking for confirmation when the target provider is remote.

| Flag | Required | Description |
|------|----------|-------------|
| `--source-type <type>` | ✓ | `code` or `text` |
| `--yes` / `-y` | | Skip the confirmation prompt |

```bash
scrybe model switch --source-type code
scrybe model switch --source-type text --yes
```

After switching, restart any connected MCP client (Claude Code, Cline) to pick up the recreated tables.

---

## Source commands

### `source add`

Add an indexable source to a project. Embedding configuration is set globally via `scrybe model` — see [Model commands](#model-commands).

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project to add the source to |
| `--source-id <id>` | ✓ | Label for this source, e.g. `code`, `gitlab-issues` |
| `--type <type>` | ✓ | `code` or `ticket` |

**For `--type code`:**

| Flag | Required | Description |
|------|----------|-------------|
| `--root <path>` | ✓ | Absolute path to repo root |
| `--languages <langs>` | | Comma-separated language hints, e.g. `ts,vue` |

**For `--type ticket` (generic fields — recommended):**

| Flag | Required | Description |
|------|----------|-------------|
| `--provider <provider>` | | `gitlab` (default), `github` or `forgejo` (Forgejo and Gitea) |
| `--url <url>` | depends | API instance URL. Required for GitLab and Forgejo (the instance root, e.g. `https://git.example.com`); optional for GitHub (default: `https://api.github.com`). |
| `--project <id>` | ✓ | Provider identifier: GitLab numeric ID or path; GitHub or Forgejo `owner/repo` |
| `--token <token>` | ✓ | Personal access token (literal or `${VAR}` for env-referenced). Validated before saving. |

**For `--type ticket` (deprecated GitLab aliases — still work with a warning):**

| Flag | Deprecated | Use instead |
|------|----------|-------------|
| `--gitlab-url <url>` | Yes | `--provider gitlab --url <url>` |
| `--gitlab-project-id <id>` | Yes | `--provider gitlab --project <id>` |
| `--gitlab-token <token>` | Yes | `--provider gitlab --token <token>` |

**Token env-variable pattern:**

Tokens can be passed as a literal string or referenced from an environment variable using `${VAR}` syntax. The variable is resolved at fetch/validate time, not at configuration time. Recommended env var names:
- GitLab: `SCRYBE_GITLAB_TOKEN`
- GitHub: `SCRYBE_GITHUB_TOKEN`
- Forgejo / Gitea: `SCRYBE_FORGEJO_TOKEN` (needs the `read:issue` and `read:repository` scopes)

```bash
# Code source
scrybe source add --project-id myrepo --source-id code \
  --type code --root /path/to/repo --languages ts,vue

# GitLab issues source (generic fields)
scrybe source add --project-id myrepo --source-id gitlab-issues \
  --type ticket \
  --provider gitlab \
  --url https://gitlab.example.com \
  --project 42 \
  --token '${SCRYBE_GITLAB_TOKEN}'

# GitHub issues source
scrybe source add --project-id myrepo --source-id github-issues \
  --type ticket \
  --provider github \
  --project owner/repo \
  --token '${SCRYBE_GITHUB_TOKEN}'

# Forgejo or Gitea issues source
scrybe source add --project-id myrepo --source-id forgejo-issues \
  --type ticket \
  --provider forgejo \
  --url https://git.example.com \
  --project owner/repo \
  --token '${SCRYBE_FORGEJO_TOKEN}'

# GitLab with literal token (deprecated style; warns once at daemon start)
scrybe source add --project-id myrepo --source-id gitlab-issues \
  --type ticket \
  --gitlab-url https://gitlab.example.com \
  --gitlab-project-id 42 \
  --gitlab-token glpat-...
```

---

### `source update`

Update an existing source's config. Only the flags you provide are changed — everything else stays as-is.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project identifier |
| `--source-id <id>` | ✓ | Source identifier |

**For `--type ticket` sources:**

| Flag | Description |
|------|-------------|
| `--url <url>` | Change the API instance base URL |
| `--project <id>` | Change the provider project ID or path |
| `--token <token>` | Rotate the personal access token (literal or `${VAR}`) |
| `--gitlab-token <token>` | (deprecated) Rotate GitLab token — use `--token` instead |
| `--gitlab-url <url>` | (deprecated) Change GitLab URL — use `--url` instead |
| `--gitlab-project-id <id>` | (deprecated) Change GitLab project — use `--project` instead |

**For `--type code` sources:**

| Flag | Description |
|------|-------------|
| `--root <path>` | Change the absolute path to repo root |
| `--languages <langs>` | Change comma-separated language hints |

```bash
# Rotate a token (generic syntax)
scrybe source update --project-id myrepo --source-id github-issues \
  --token '${SCRYBE_GITHUB_TOKEN}'

# Rotate a GitLab token (deprecated)
scrybe source update --project-id myrepo --source-id gitlab-issues \
  --gitlab-token glpat-newtoken
```

---

### `source remove`

Remove a source from a project and drop its vector table.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project identifier |
| `--source-id <id>` | ✓ | Source identifier |

---

## Index commands

### `index`

Index or reindex a project (all sources), specific sources, or all registered projects.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | | Project to index (required unless `--all`) |
| `--source-ids <ids>` | | Comma-separated source IDs to index, e.g. `primary,gitlab-issues`. Required when using `--full` |
| `--all` | | Incrementally reindex all registered projects |
| `--full` | | Full reindex — clears and rebuilds from scratch. Requires `--source-ids` |
| `--incremental` | | Only process changed files / updated issues since last run (default) |
| `--branch <name>` | | Branch to index for code sources (default: current HEAD). Ignored for ticket sources. Errors if `<name>` is not a resolvable git ref (use `origin/<name>` for remote-only branches) |
| `--no-brake` | | Do not pause or cap this run when the machine is busy, low on memory or hot. Applies to this run only; `SCRYBE_HOST_BRAKE=0` turns the brake off everywhere. With a local model the run still embeds on the daemon's indexing thread at that thread's CPU priority |
| `--detach` | | Submit the job to the daemon and return immediately with the job_id (no progress stream). For CI/scripted use. |

When the scrybe daemon is running, `scrybe index` routes the job through the daemon queue (serialised writes, no cross-process LanceDB conflicts). Use `SCRYBE_NO_AUTO_DAEMON=1` to force in-process mode.

Incremental deletion: files removed from disk are removed from branch-scoped search after the next incremental run. The underlying LanceDB rows remain as orphans until `scrybe gc` is run.

```bash
# Incremental reindex of all registered projects
scrybe index --all

# Incremental reindex of all sources in a project (default mode)
scrybe index --project-id myrepo

# Full reindex of specific sources
scrybe index --project-id myrepo --source-ids primary --full
scrybe index --project-id myrepo --source-ids primary,gitlab-issues --full

# Incremental reindex of one source
scrybe index --project-id myrepo --source-ids gitlab-issues

# Index a specific git branch
scrybe index --project-id myrepo --source-ids primary --branch feat/my-feature

# Submit to daemon and return job_id immediately (CI use)
scrybe index --project-id myrepo --detach

# Index at full speed even while the machine is busy
scrybe index --project-id myrepo --source-ids primary --no-brake
```

---

### `index-ephemeral`

Index an open MR's remote branch under a throwaway `_ephemeral/` label, so it can be searched without disturbing the project's normally indexed branches. Waits for the index to finish before returning.

scrybe does **not** fetch the branch itself — fetch the ref first (e.g. `git fetch origin <branch>`), then run this command. Errors clearly if `<branch>` isn't a resolvable git ref locally.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project identifier |
| `--branch <name>` | ✓ | Already-fetched MR branch, or a full ref (e.g. `refs/scrybe-ephemeral/mr-42`, `origin/feature-x`) |
| `--source-id <id>` | | Source identifier (default: `primary`) |
| `--label <label>` | | Override the ephemeral label (still forced under the `_ephemeral/` prefix) |

Label rule: defaults to `_ephemeral/mr-<branch>`. Never creates a `branch pin` entry and is invisible to the fetch-poller — run `drop-ephemeral` to remove it once the MR closes.

```bash
scrybe index-ephemeral --project-id myrepo --branch mr-42-feature
```

---

### `drop-ephemeral`

Remove an `_ephemeral/` label created by `index-ephemeral`: deletes its `branch_tags`/`branch_state`/hash-cache entries, then runs a source-scoped `gc` to reclaim the chunks that were unique to it. Chunks still shared with another indexed branch (unchanged files) are left alone.

Refuses to drop any label that isn't under the `_ephemeral/` prefix — this command must never remove a real branch like `dev` or `master`. Dropping an already-gone label is a no-op success.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project identifier |
| `--label <label>` | ✓ | The `_ephemeral/...` label to drop |
| `--source-id <id>` | | Source identifier (default: `primary`) |

```bash
scrybe drop-ephemeral --project-id myrepo --label _ephemeral/mr-42-feature
```

---

### `jobs`

List background reindex jobs from the current process.

| Flag        | Required | Description                       |
|-------------|----------|-----------------------------------|
| `--running` |          | Show only currently running jobs  |

```bash
scrybe jobs
scrybe jobs --running
```

---

### `gc`

Remove orphaned chunks from the vector store. Orphans accumulate when branches are deleted or full reindexes are skipped — they waste disk space and slightly skew search scores.

**Only operates on code sources** (since v0.14.1). Non-code sources (GitLab issues, etc.) are branch-agnostic and don't participate in `branch_tags` — a "stale" ticket chunk means its upstream issue was deleted, which can't be detected without an API fetch. That's a future `scrybe reconcile` command.

**Daemon routing:** When the daemon is running, `scrybe gc` (without `--dry-run`) routes jobs through the daemon queue. This serializes gc with any in-flight reindex jobs on the same project, preventing LanceDB write conflicts. The command also cancels any pending auto-gc jobs in scope and resets idle timers so auto-gc doesn't immediately re-fire. Falls back to direct in-process execution when the daemon is down.

**Auto-GC:** The daemon automatically schedules gc jobs on two triggers — see the [Auto-GC section](#auto-gc) for details.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | | Limit GC to a specific project (default: all projects) |
| `--dry-run` | | Report orphans without deleting (always runs in-process, never queued) |

A chunk is orphaned when no `branch_tags` row references it (it was never re-tagged after its branch was dropped).

```bash
# Dry run — see what would be deleted
scrybe gc --dry-run

# Remove orphans in a single project
scrybe gc --project-id myrepo

# Remove orphans across all projects
scrybe gc
```

Run after deleting a long-lived branch or after migrating from v0.13.x.

---

## Search commands

### `search`

Semantic search over indexed code sources.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project to search |
| `--top-k <n>` | | Number of results (default: 10) |
| `--branch <name>` | | Branch to search (default: current HEAD for code sources). Accepts short names (`dev`) or qualified refs (`origin/dev`) — scrybe resolves whichever form is indexed. |
| `<query>` | ✓ | Natural language search query (positional) |

```bash
scrybe search --project-id myrepo "authentication login flow"
scrybe search --project-id myrepo --branch feat/my-feature "new feature implementation"
```

Example output:

```
[0.842] src/auth/login.ts:12-34 (typescript) · loginUser
  Branches: master, feat/my-feature
export function loginUser(email: string, password: string) {
```

Each hit shows a `Branches: ...` line when the chunk is indexed on one or more branches. The list is sorted master/main first, then alphabetical.

---

### `search knowledge`

Semantic search over indexed knowledge sources (GitLab issues, etc.).

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project to search |
| `--source-id <id>` | | Limit to a specific source |
| `--item-types <types>` | | Comma-separated item type filter. Known values: `ticket` (issue bodies), `ticket_comment` (individual comments) |
| `--top-k <n>` | | Number of results (default: 10) |
| `<query>` | ✓ | Natural language search query (positional) |

```bash
scrybe search knowledge --project-id myrepo "password reset broken"
scrybe search knowledge --project-id myrepo --item-types ticket "login error"
scrybe search knowledge --project-id myrepo --item-types ticket_comment "architectural decision"
```

**Output format:** each result prints a header line with score, URL, and item type, followed by optional metadata and a content excerpt:

```
[0.832] https://gitlab.example.com/project/-/issues/123 (ticket)
  Author: alice  2024-06-01T10:00:00Z
  state:open  labels:[bug,frontend]  assignees:[alice]  milestone:26.4 (due 2026-07-01)
The password reset flow fails when...
```

The metadata line is omitted when no metadata is available (e.g. non-ticket sources). `confidential` appears as a plain marker when the issue was marked confidential. There are **no new input flags** — metadata is returned passthrough for every result.

---

## Daemon commands

### `daemon start`

Run the daemon attached to this terminal (use `daemon up` to start it in the background). Writes a pidfile at `<DATA_DIR>/daemon.pid`. Exits 1 if a daemon is already running.

```bash
scrybe daemon start
```

---

### `daemon stop`

Requests a graceful shutdown (SIGTERM) and waits up to 5 s for the daemon to exit.

A daemon with an in-flight reindex does **not** exit immediately — it finishes its
current work first, up to `SCRYBE_DAEMON_SHUTDOWN_MAX_WAIT_MS` (30 minutes by
default). That is deliberate: cutting a reindex off mid-write is worse than waiting.
While draining it keeps answering `scrybe status` and refuses only new work.

```bash
scrybe daemon stop
scrybe daemon stop --force   # don't wait for an in-flight reindex
```

| Flag | Description |
| --- | --- |
| `--force` | Abandon the drain — a second SIGTERM makes the daemon exit immediately, cancelling in-flight reindex jobs. |

**Exit codes:** `0` = the daemon is gone (confirmed, not assumed), `3` = stop accepted
but the daemon is still draining, `1` = the process could not be signalled at all.

Exit `0` means the daemon has actually exited, so `scrybe daemon stop && …` is safe to
chain. If you need the daemon gone before the next step, either use `--force` or treat
exit `3` as "not done yet" and retry — do not assume a zero-length wait was enough:

```bash
scrybe daemon stop || scrybe daemon stop --force
```

---

### `daemon status`

**Deprecated** — use `scrybe status` instead. Prints a deprecation notice to stderr, then delegates to `scrybe status`. Will be removed in v2.0.

```bash
scrybe status          # use this instead
scrybe status --watch  # live dashboard
```

---

### `daemon restart`

Stop the running daemon, then start a new one attached to this terminal, as `daemon start` does: the command doesn't return until that daemon exits. To switch to a newly installed version, run `scrybe daemon stop` instead and let the next scrybe call or MCP session start the new daemon.

```bash
scrybe daemon restart
scrybe daemon restart --force   # don't wait for an in-flight reindex
```

| Flag | Description |
| --- | --- |
| `--force` | Abandon the drain — the old daemon exits immediately, cancelling in-flight reindex jobs. |

If the running daemon does not stop, `restart` **refuses and exits 1** rather than starting a
second one — a replacement could not take ownership of the data directory anyway, and would exit
silently. Use `--force`, or wait for the in-flight work to finish.

---

### `daemon install`

Register the daemon as a per-user autostart entry so it starts at login (always-on mode). No admin / sudo required. Platform-specific:

- **Windows** — logon Scheduled Task via `schtasks`; fallback to `HKCU\Software\...\Run`
- **macOS** — `~/Library/LaunchAgents/com.scrybe.daemon.plist` + `launchctl bootstrap`
- **Linux (systemd)** — `~/.config/systemd/user/scrybe.service` + `systemctl --user enable --now`
- **Linux (non-systemd)** — `@reboot` line in `crontab`

The autostart entry runs a script in DATA_DIR (`daemon-autostart.sh` / `.cmd`) that sets `SCRYBE_DAEMON_KEEP_ALIVE=1`, so the daemon disables its idle-shutdown timers, and starts the scrybe binary that ran `daemon install`. Run `daemon install` again after upgrading scrybe; an entry written by a 0.x version keeps starting the old daemon.

| Flag | Required | Description |
|------|----------|-------------|
| `--force` | | Reinstall even if already installed |

```bash
scrybe daemon install
scrybe daemon install --force   # reinstall / repair
```

---

### `daemon uninstall`

Remove the daemon autostart entry. Does not stop a running daemon or delete DATA_DIR.

```bash
scrybe daemon uninstall
```

---

### `daemon ensure-running`

Start the daemon if not running; no-op if already running. Quiet by default (no output). Intended for scripts and autotests that need the daemon up without interactive prompts.

**This blocks** until the daemon is verified healthy (up to 15 s on a cold start) and **exits 1 if
it could not be started**. It previously returned 0 unconditionally. A `set -e` script that chains
off `daemon ensure-running` will now stop when the daemon genuinely failed to come up, which is the
intent — but it is a behaviour change if you relied on it never failing.

| Flag | Required | Description |
|------|----------|-------------|
| `--verbose` | | Print status to stdout |

```bash
scrybe daemon ensure-running
scrybe daemon ensure-running --verbose
```

---

### `daemon refresh`

Trigger an immediate incremental reindex for a project by posting to the daemon's `/kick` endpoint. The request counts as started by you, so the daemon runs it even for work it stopped re-queueing after repeated restarts. Git hooks call the hidden `daemon kick` instead, which sends a background request.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | | Project to kick (default: all projects) |
| `--source-id <id>` | | Limit to a specific source |
| `--branch <name>` | | Branch to reindex (default: current HEAD) |
| `--mode <mode>` | | `full` or `incremental` (default: `incremental`) |

```bash
scrybe daemon refresh --project-id myrepo
```

---

## Hook commands

### `hook install`

Append a marker-delimited scrybe block to `.git/hooks/post-commit`, `post-checkout`, `post-merge`, and `post-rewrite`. Safe to run on repos with existing hook content — only the scrybe block is added. Idempotent.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project to install hooks for |

```bash
scrybe hook install --project-id myrepo
```

---

### `hook uninstall`

Remove the scrybe marker block from all git hooks in the project. Non-scrybe hook content is preserved.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project to remove hooks from |

```bash
scrybe hook uninstall --project-id myrepo
```

---

## Branch commands

Pinned branches are code branches the daemon keeps indexed in the background (via periodic `git fetch` + incremental reindex). Only `code` sources support pinning.

### `branch list --pinned`

Print the pinned branches for a project source.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project identifier |
| `--source-id <id>` | | Source identifier (default: `primary`) |

```bash
scrybe branch list --pinned --project-id cmx-ionic
```

---

### `branch pin`

Add one or more branch names to the pinned list. Merges with the existing list (deduped). Emits a warning for unknown remote refs or when the total count exceeds 20. If the daemon is running, newly-pinned branches are backfilled immediately.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project identifier |
| `--source-id <id>` | | Source identifier (default: `primary`) |
| `<branch...>` | ✓ | Branch names (positional) |

```bash
scrybe branch pin --project-id cmx-ionic main dev dev-2 dev-3 beta
```

---

### `branch unpin`

Remove specific branch names from the pinned list. Orphaned chunks remain until `scrybe gc` is run.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project identifier |
| `--source-id <id>` | | Source identifier (default: `primary`) |
| `<branch...>` | ✓ | Branch names to remove (positional) |

```bash
scrybe branch unpin --project-id cmx-ionic dev-3
```

---

### `branch unpin --all`

Remove all pinned branches for a source. Asks for confirmation unless `--yes` is passed.

| Flag | Required | Description |
|------|----------|-------------|
| `--project-id <id>` | ✓ | Project identifier |
| `--source-id <id>` | | Source identifier (default: `primary`) |
| `--yes` | | Skip confirmation prompt |

```bash
scrybe branch unpin --all --project-id cmx-ionic --yes
```

---

## Auto-GC

The daemon automatically schedules gc jobs to keep orphan chunks under control. Two triggers:

**Idle trigger:** After `SCRYBE_AUTO_GC_IDLE_MS` (default 5 min) of no queue activity for a project, the daemon checks for orphan chunks before enqueuing. It compares live LanceDB row counts against branch-tag counts for each code source. If all sources are balanced (no orphans), the gc enqueue is skipped — observable as an `auto-gc.skipped` event on the daemon SSE stream. If any source has more LanceDB rows than tagged chunks, or if the check fails (e.g. table locked), gc is enqueued. Timer state is process-memory only — a daemon restart starts a fresh idle window.

**Ratio trigger:** After each `indexSource` job completes, the daemon computes:
```
orphan_ratio = (LanceDB chunk count − tagged chunk count) / LanceDB chunk count
```
If `orphan_ratio > SCRYBE_AUTO_GC_RATIO` (default 15%) **and** no gc has run for that project in the last `SCRYBE_AUTO_GC_RATIO_DEBOUNCE_MS` (default 30 min), a gc job is enqueued. If the last gc for the project **failed**, the debounce is reset immediately so the next ratio check can fire without waiting.

**Auto-gc uses compaction-with-grace** (60s grace window) rather than full-purge. Manual `scrybe gc` uses full-purge compaction.

**Master disable:** Set `SCRYBE_AUTO_GC=0` to disable both triggers. Manual `scrybe gc` and the MCP `gc` tool continue to work regardless.

**Manual gc preempts auto-gc:** When `scrybe gc` or `mcp__scrybe__gc` is invoked, any pending auto-gc jobs in the same project scope are cancelled first, and idle timers are reset, to avoid redundant back-to-back runs.

**Daemon SSE events emitted by auto-gc:**

| Event | When |
|-------|------|
| `auto-gc.scheduled` | Idle or ratio trigger enqueued a gc job |
| `auto-gc.completed` | Auto-triggered gc job finished successfully |
| `auto-gc.failed` | Auto-triggered gc job failed |
| `auto-gc.skipped` | Idle trigger ran orphan check, found none, skipped enqueue |

---

## Environment variables

All variables are read from `<DATA_DIR>/.env` (lower priority) or from the OS environment / MCP server config (higher priority, takes precedence). The `<DATA_DIR>/.env` file is the only `.env` path consulted — `.env` in the current working directory or the scrybe repo root are not read.

### Embedding (code sources)

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_CODE_EMBEDDING_BASE_URL` | — | Base URL for the OpenAI-compatible embedding API (e.g. `https://api.voyageai.com/v1`) |
| `SCRYBE_CODE_EMBEDDING_API_KEY` | — | API key for the code embedding provider |
| `SCRYBE_CODE_EMBEDDING_MODEL` | auto-resolved | Embedding model name. Auto-resolved from the provider when the base URL is known |
| `SCRYBE_CODE_EMBEDDING_DIMENSIONS` | auto-resolved | Embedding output dimensions |
| `SCRYBE_LOCAL_EMBEDDER` | — | Set to a model ID (e.g. `Xenova/multilingual-e5-small`) to use local offline inference instead of an API |
| `SCRYBE_EMBED_BATCH_SIZE` | `100` | Number of chunks per embedding API call |
| `SCRYBE_EMBED_BATCH_DELAY_MS` | `0` | Delay (ms) between embedding API batches |

### Embedding (knowledge / ticket sources)

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_KNOWLEDGE_EMBEDDING_BASE_URL` | inherits code | Base URL override for knowledge sources |
| `SCRYBE_KNOWLEDGE_EMBEDDING_API_KEY` | inherits code | API key override for knowledge sources |
| `SCRYBE_KNOWLEDGE_EMBEDDING_MODEL` | inherits code | Model override for knowledge sources |
| `SCRYBE_KNOWLEDGE_EMBEDDING_DIMENSIONS` | inherits code | Dimensions override for knowledge sources |

### Reranking

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_RERANK` | — | Set `true` to enable reranking. Auto-enabled when Voyage AI is the embedding provider |
| `SCRYBE_RERANK_API_KEY` | — | API key for the reranker |
| `SCRYBE_RERANK_BASE_URL` | auto | Base URL for the reranking API (default: Voyage AI when auto-detected) |
| `SCRYBE_RERANK_MODEL` | `rerank-2.5` | Reranker model name |
| `SCRYBE_RERANK_FETCH_MULTIPLIER` | `5` | Fetch this many extra results for reranking |
| `SCRYBE_RERANK_BLEND_TOP3` | `0.75,0.25` | Retrieval,rerank blend weights for results at original rank ≤ 3 |
| `SCRYBE_RERANK_BLEND_TAIL` | `0.40,0.60` | Retrieval,rerank blend weights for results at original rank ≥ 11 |

### Indexing and the host brake

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_INDEX_THREADS` | adaptive | Fix the number of CPU threads the local embedding model uses for indexing. A positive integer; invalid values are ignored with a warning |
| `SCRYBE_HOST_BRAKE` | `1` | Set `0` to turn off pausing and thread capping everywhere. `scrybe index --no-brake` does the same for one run |
| `SCRYBE_BRAKE_PARK_RSS_MB` | midpoint of the two daemon RSS ceilings | Own memory (MB) above which a running job parks itself so the daemon can restart and pick it up. A value below `SCRYBE_DAEMON_MAX_RSS_MB` is raised to it; one at or above `SCRYBE_DAEMON_MAX_RSS_HARD_MB` is lowered to just under it. Parking is off when either `SCRYBE_DAEMON_MAX_RSS_MB` or `SCRYBE_DAEMON_MAX_RSS_HARD_MB` is `0` |
| `SCRYBE_LOCAL_EMBED_TOKEN_BUDGET` | `1024` | Padded token slots in one forward pass of the local model; smaller passes let searches in sooner during indexing and lower the peak |
| `SCRYBE_EMBED_IDLE_SECS` | `300` | Seconds without use before the daemon unloads the local model; `0` keeps it loaded |
| `SCRYBE_ORT_ARENA` | unset | onnxruntime memory pool: unset returns it after each call, `0` off, `1` kept for the process |

`SCRYBE_EMBED_WORKER` and `SCRYBE_SCAN_CONCURRENCY` are ignored since 1.0, and `SCRYBE_RERANK_PROVIDER=local` is no longer supported.

### Daemon and auto-gc

| Variable | Default | Description |
|----------|---------|-------------|
| `SCRYBE_AUTO_GC` | `1` | Set `0` to disable both auto-gc triggers |
| `SCRYBE_AUTO_GC_IDLE_MS` | `300000` | Per-project idle window (ms) before idle gc fires |
| `SCRYBE_AUTO_GC_RATIO` | `0.15` | Orphan-ratio threshold (0–1) for ratio trigger |
| `SCRYBE_AUTO_GC_RATIO_DEBOUNCE_MS` | `1800000` | Min time (ms) between ratio-triggered gcs per project |
| `SCRYBE_LANCE_COMPACT_THRESHOLD` | `10` | Lance version count threshold that triggers compaction |
| `SCRYBE_LANCE_GRACE_MS` | `60000` | Grace window (ms) before `compactTableWithGrace` runs |
| `SCRYBE_NO_AUTO_DAEMON` | — | Set `1` to prevent auto-spawning the daemon |
| `SCRYBE_DAEMON_MAX_CONCURRENT` | `max(1, cpus/2)` | Max simultaneous jobs in daemon queue |
| `SCRYBE_DAEMON_CGROUP_MAX_MB` | `4096` | Kernel-enforced memory ceiling (MB) applied when the daemon is started, on Linux with a reachable systemd user session. Set `0` to disable |
| `SCRYBE_DAEMON_RSS_GUARD_WATCHDOG_MS` | `120000` | How long (ms) the daemon waits after ordering a memory-ceiling self-restart before forcing an exit |
| `SCRYBE_DAEMON_RSS_GUARD_WATCHDOG_MAX_MS` | `1800000` | Ceiling (ms) on the watchdog window above after repeated failed restarts |
| `SCRYBE_DAEMON_ENV_PASSTHROUGH` | — | Linux only. Extra environment variable names, comma or space separated, that a background daemon receives from the process that starts it; everything not on the built-in list or referenced as `${VAR}` in your config is otherwise dropped. See [daemon.md](daemon.md#what-the-daemon-inherits-linux) |
| `SCRYBE_DEBUG_INDEXER` | — | Set `1` to enable verbose indexer diagnostic logging |
| `SCRYBE_DEBUG_FETCH_POLLER` | — | Set `1` to emit a per-cycle `fetch-poller.tick` event (with `branchesPolled` / `deltasFound` / `outOfBandDetected` counters) for daemon fetch-poller observability |
