# Getting Started

## 1. Install

```bash
npm install -g scrybe-cli
scrybe --version
```

You need Node.js 18 or newer for the npm launcher, and Linux x64 or arm64 (glibc 2.35+, e.g. Ubuntu 22.04 or Debian 12), macOS (Apple silicon or Intel) or Windows x64. npm installs the prebuilt binary for your system as an optional dependency, so don't pass `--omit=optional`. To build from source instead, see [CONTRIBUTING.md](../CONTRIBUTING.md).

## 2. Choose an embedding model (optional)

Out of the box scrybe uses a local model: no API key, and no network access after a one-time download of about 120 MB. `scrybe init` is the easy way to change that, and it also covers steps 3, 5 and 7 below.

To use a hosted provider without the wizard, add a preset and assign it. For Voyage AI, whose `voyage-code-3` model is trained on code:

```bash
echo 'SCRYBE_VOYAGE_API_KEY=pa-...' >> ~/.local/share/scrybe/.env   # Linux path; `scrybe doctor` shows yours
scrybe model preset add voyage-code --provider voyage --model voyage-code-3 --credentials '${SCRYBE_VOYAGE_API_KEY}'
scrybe model assign --code voyage-code
scrybe model switch --source-type code                             # rebuilds every code index with the new model
```

See [configuration.md](configuration.md#choosing-the-embedding-model) for all options.

## 3. Register a project

Projects are containers. Add sources to them separately.

```bash
# Create the project
scrybe project add --id myrepo --desc "My frontend"

# Add a code source
scrybe source add -P myrepo -S code \
  --type code --root /absolute/path/to/repo --languages ts,vue

# Optionally add an issues source (GitLab here; GitHub and Forgejo work the same way)
scrybe source add -P myrepo -S gitlab-issues \
  --type ticket \
  --provider gitlab \
  --url https://gitlab.example.com \
  --project 42 \
  --token '${SCRYBE_GITLAB_TOKEN}'
```

## 4. (Optional) Add a `.scrybeignore`

Place a `.scrybeignore` in the repo root to fine-tune what gets indexed. Uses gitignore syntax. Negation patterns (`!path`) can override both `.gitignore` and Scrybe's built-in skip lists.

```gitignore
# Exclude large test fixtures
tests/fixtures/

# Force-include a gitignored build artifact
!dist/api-types.d.ts
```

See [configuration.md](configuration.md#scrybeignore) for full details.

## 5. Index

```bash
# Full index (required first time)
scrybe index -P myrepo --full

# Or index a single source
scrybe index -P myrepo -S code --full
```

After the initial full index, use `--incremental` for day-to-day resyncs — it only processes changed files/issues.

## 6. Search

```bash
# Search code
scrybe search code -P myrepo "authentication login flow"

# Search knowledge (issues, etc.)
scrybe search knowledge -P myrepo "password reset broken"
```

## 7. Connect to Claude Code (MCP)

First, install the daemon for autostart so MCP probes connect instantly:

```bash
scrybe daemon install
```

Then add to `~/.claude.json` under `mcpServers`:

```json
"scrybe": {
  "type": "stdio",
  "command": "scrybe",
  "args": ["mcp"]
}
```

Restart Claude Code. The `mcp__scrybe__*` tools become available in all projects. `scrybe mcp` is a small relay that talks HTTP to the shared daemon; the index and the embedding model live only in the daemon, so the relay starts at once.

### LLM-guided first-run setup over MCP

If you prefer to configure scrybe entirely from within Claude Code (no terminal), the MCP tools support a guided setup flow. On a fresh install or when the daemon is unavailable, the MCP relay serves three lightweight tools (`status`, `doctor`, `init`) even before the daemon is running. You can ask Claude Code to set up scrybe, and it will walk you through the following steps:

1. **`status`** — check whether scrybe is already configured and whether the daemon is running.
2. **`doctor`** — run a full health check and surface any `fail`-status checks with their `remedy` instructions.
3. **`init`** — configure the embedding provider and enqueue an initial index. The simplest call uses the built-in local model (no API key required):
   ```json
   { "code_provider": "local" }
   ```
   For Voyage AI (recommended — code-optimized):
   ```json
   { "code_provider": "voyage", "code_api_key": "<your key>" }
   ```
4. **`reindex_status`** — poll progress using the `job_id` returned by `init`. If the local model hasn't been downloaded before, the task `phase` will start at `"downloading-model"` with a `percent` field (0–100) showing download progress. This is a one-time ~120 MB download. Phases then progress through `"scanning"` → `"embedding"` → `"done"`.
5. After `phase: "done"`, call `status` once more to confirm setup is complete.

If setup was completed while the daemon was unavailable (the 3-tool degraded state), no action is needed — the tool surface upgrades itself to the full toolset automatically once the daemon is ready, within a bounded window (a few minutes; see `SCRYBE_MCP_LISTCHANGED_POLL_CEILING_MS` in the configuration reference). If the session has been sitting idle longer than that, the next tool call you make still picks up the change.

## Day-to-day workflow

```bash
# After pulling new code
scrybe index -P myrepo -S code --incremental

# After new issues/comments in GitLab
scrybe index -P myrepo -S gitlab-issues --incremental
```

Or trigger it from Claude Code:
```
mcp__scrybe__reindex_source(project_id="myrepo", source_id="code", mode="incremental")
```
