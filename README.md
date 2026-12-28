<p align="center">
  <img src="assets/banner-1536x512.png" alt="scrybe — code memory for AI agents" width="100%">
</p>

<p align="center">
  <a href="https://www.npmjs.com/package/scrybe-cli"><img src="https://img.shields.io/npm/v/scrybe-cli" alt="npm version"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-yellow.svg" alt="License: MIT"></a>
</p>

**Let your coding agent search your code and your issue tracker by meaning, on your own machine.**

scrybe indexes your repositories and their GitHub, GitLab or Forgejo issues, re-indexes files within seconds of a change while a client is open, and gives Claude Code, Cursor and other MCP clients tools to search it. You can search from the command line too.

- **Local by default.** Indexing and search run on your machine, with no account and no API key, and scrybe sends your code nowhere. (Your agent still sends the results it reads to its own model provider, like any file it opens.) You can switch to Voyage AI, OpenAI or your own embedding endpoint if you prefer.
- **One native program.** scrybe 1.0 is written in Rust, with its database built in. No Docker, no database server.
- **One index for every client.** All your editors and agents share a single background process, so opening five sessions doesn't load five copies.
- **Code and issues together.** Ask where something is implemented, or whether anyone has reported it before.
- **Polite.** Background indexing pauses while other programs need the machine.

## Quick start

```bash
npx scrybe-cli@latest init
```

The wizard downloads the embedding model (about 120 MB, once), finds your repositories, builds the first index and adds scrybe to your MCP client. Restart the client, then ask it something like:

> How does login work in this project?
>
> Has anyone reported uploads failing on slow connections?

The second question needs your issue tracker connected, which takes a read-only access token: see [Knowledge sources](#knowledge-sources).

The first index runs on your CPU, so a large repository on a small machine can take hours. After that only changed files are indexed again.

**You need** Node.js 18 or newer (only for the small npm launcher), about 250 MB of disk space for the program, and one of these systems:

| System | Versions |
| --- | --- |
| Linux, x64 or arm64 | glibc 2.35 or newer: Ubuntu 22.04, Debian 12 or later |
| macOS | Apple silicon or Intel |
| Windows | x64 |

npm picks the right prebuilt program for your system as an optional dependency, so don't install with `--omit=optional` or `--no-optional`.

## Why not just let the agent grep?

For exact names, or in a small repository, grep is usually enough. scrybe helps when you or your agent don't know which words the code uses, or when the answer sits in an old issue that describes the problem differently:

> **"How does incremental reindex decide which files changed?"**
>
> In scrybe's own code, `grep "files changed"` finds nothing under `rust/src`, because nobody wrote that phrase. scrybe finds the lines in `rust/src/index.rs` that compare each file's stored hash with its current one.

The default model, `multilingual-e5-small`, handles about 100 languages, so you can ask in Russian or Chinese and find English code.

## Connect an MCP client

`scrybe init` does this for you. To do it by hand, install scrybe globally:

```bash
npm install -g scrybe-cli
```

add it to your client's MCP servers (`~/.claude.json` for Claude Code):

```json
{
  "mcpServers": {
    "scrybe": {
      "type": "stdio",
      "command": "scrybe",
      "args": ["mcp"]
    }
  }
}
```

then restart the client and ask it to add this repository to scrybe and index it, or use the [command line](#cli).

Prefer no global install? Use `"command": "npx", "args": ["-y", "scrybe-cli@latest", "mcp"]`, and write `npx scrybe-cli@latest` wherever these docs say `scrybe`.

Every client talks to one shared background process, the daemon, which holds the index and the model. It starts on the first call and stops when no client is left; `scrybe daemon install` keeps it running from login, so indexing carries on between sessions.

You need credentials only for an issue tracker or a hosted embedding provider. They go in the `.env` file in scrybe's data folder, which `scrybe doctor` shows.

### MCP tools

Your agent will mostly use the first three; the rest manage indexing.

| Tool | Description |
| --- | --- |
| `search_code` | Find code by meaning |
| `search_knowledge` | Find issues and comments by meaning |
| `lookup_symbol` | Find a function or class by its exact name |
| `list_projects` · `add_project` · `update_project` · `remove_project` | Manage projects (a project groups a repository with its issues) |
| `add_source` · `update_source` · `remove_source` | Manage what a project indexes: a code repository, an issue tracker |
| `reindex_all` · `reindex_project` · `reindex_source` · `reindex_status` · `cancel_reindex` | Background reindexing |
| `list_jobs` · `queue_status` · `gc` | Running jobs, and cleaning up leftovers |
| `status` · `doctor` · `init` | Health check and first-time setup from inside the client |
| `index_ephemeral` · `drop_ephemeral` | Index a pull request's branch for a while, then drop it |
| `add_embedding_preset` · `assign_preset` | Choose embedding models |
| `list_branches` · `list_pinned_branches` · `pin_branches` · `unpin_branches` | Branch indexing |
| `set_private_ignore` · `get_private_ignore` · `list_private_ignores` | Per-source ignore rules |

Full parameter docs: [docs/mcp-reference.md](docs/mcp-reference.md).

## How it works

```
Claude Code (any project)
    ↕ MCP stdio
scrybe mcp (relay, one per client)
    ↕ HTTP on 127.0.0.1
scrybe daemon (one per machine)  ──►  LanceDB (embedded)
                     ├── code_{hash}       ← search_code
                     └── knowledge_{hash}  ← search_knowledge
```

- **Chunks that follow the code** — Tree-sitter aligns chunk boundaries to real functions/classes/methods
  (TypeScript, TSX, JS, JSX, C#, Vue, Python, Go, Ruby, Rust, Java). Each chunk carries its enclosing
  `symbol_name`. Unsupported languages fall back to sliding-window chunking.
- **Hybrid search** — BM25 full-text runs alongside vector search, fused with Reciprocal Rank Fusion
  (on by default). On large indexes the vector side is served by a native quantized ANN index, built and
  maintained automatically in the background.
- **Optional reranking** — post-retrieval re-scoring via a reranking provider (e.g. Voyage `rerank-2.5`);
  see [docs/configuration.md](docs/configuration.md#reranking).

scrybe is written in Rust and builds on [LanceDB](https://lancedb.com), [Tree-sitter](https://tree-sitter.github.io) and [ONNX Runtime](https://onnxruntime.ai).

Data lives in the OS user data dir (`~/.local/share/scrybe/`, `%LOCALAPPDATA%\scrybe\` on Windows,
`~/Library/Application Support/scrybe/` on macOS). Tuning knobs: [docs/configuration.md](docs/configuration.md).

## Knowledge sources

Issues and their comments from GitHub, GitLab and Forgejo are searched with `search_knowledge`. After the first run only what changed is fetched:

```bash
# GitLab
scrybe source add -P myrepo -S gitlab-issues --type ticket --provider gitlab \
  --url https://gitlab.example.com --project 42 --token '${SCRYBE_GITLAB_TOKEN}'

# GitHub (fine-grained PAT: Issues + Metadata read-only)
scrybe source add -P myrepo -S github-issues --type ticket --provider github \
  --project owner/repo --token '${SCRYBE_GITHUB_TOKEN}'

# Forgejo
scrybe source add -P myrepo -S forgejo-issues --type ticket --provider forgejo \
  --url https://git.example.com --project owner/repo --token '${SCRYBE_FORGEJO_TOKEN}'

scrybe index -P myrepo -S github-issues --full
```

Tokens are referenced via `${VAR}` and resolved at fetch time. Details: [docs/configuration.md](docs/configuration.md).

## Embedding providers

The default is a local model. To use Voyage AI, OpenAI or any OpenAI-compatible endpoint instead, run `scrybe init` again, or add a preset and assign it:

```bash
echo 'SCRYBE_VOYAGE_API_KEY=pa-...' >> ~/.local/share/scrybe/.env   # Linux path; `scrybe doctor` shows yours
scrybe model preset add voyage-code --provider voyage --model voyage-code-3 --credentials '${SCRYBE_VOYAGE_API_KEY}'
scrybe model assign --code voyage-code
scrybe model switch --source-type code                             # rebuilds every code index with the new model
```

Vectors from different models can't be mixed, so changing the model means a full reindex. Code and issues can use different models. Details: [docs/configuration.md](docs/configuration.md).

## CLI

Projects are containers; sources are the indexable units (a code repo, an issues feed).

```bash
scrybe project add --id myrepo --desc "My project"
scrybe source add -P myrepo -S primary --type code --root /path/to/repo --languages ts,vue
scrybe index -P myrepo -I                                  # incremental index
scrybe search code -P myrepo "authentication login flow"   # search
scrybe status                                              # project/index status
scrybe doctor [--repair]                                   # health check + repair
```

Full command reference: [docs/cli-reference.md](docs/cli-reference.md).

## Background service

The daemon **starts on demand** when Claude Code calls any scrybe MCP tool and shuts down when idle — no
setup needed for basic use. To keep it running between sessions (auto-indexing new commits in the
background):

```bash
scrybe daemon install                     # per-user autostart (no admin)
scrybe hook install -P myrepo             # opt-in: git commit/checkout/merge → instant reindex
scrybe branch pin -P myrepo main dev      # index branches beyond current HEAD
```

Architecture, autostart, and pinned branches: [docs/daemon.md](docs/daemon.md).

## Upgrading & uninstalling

- **Global install:** exit Claude Code and other MCP clients first, then `scrybe daemon stop --force && npm install -g scrybe-cli@latest`. `--force` is deliberate: a plain `daemon stop` exits non-zero while the daemon finishes an in-flight reindex, which would short-circuit the `&&` and skip the upgrade.
- **npx users:** new sessions pick up the latest version. Run `scrybe daemon stop` (or `npx scrybe-cli@latest daemon stop`) so the next session starts the new daemon.
- **Always-on service:** run `scrybe daemon install` again after an upgrade.
- **Upgrading from 0.x:** see [below](#what-changed-in-10). Going back is `npx scrybe-cli@0.56`, which opens the same data directory.
- **Uninstall:** `scrybe uninstall` reverses everything scrybe writes outside the binary (daemon, MCP
  entries, git-hook blocks, DATA_DIR — with timestamped backups), then `npm uninstall -g scrybe-cli`.

### What changed in 1.0

1.0 replaced the earlier Node.js version with a native program. Commands, tool names and the index on disk stayed the same, and so did all but a few settings, so no reindex is needed. Stop the old background process before upgrading; the [1.0.0 release notes](https://github.com/siaarzh/scrybe/releases/tag/v1.0.0) have the steps.

Measured on a mini PC (Intel N100, 16 GB, Linux), one or two runs each, so expect different numbers on yours. The runs used the optional code model `jina-embeddings-v2-base-code`, which indexes about 2.4 times slower than the default. A chunk is roughly one function.

| | 0.56 (Node.js) | 1.0 (Rust) |
| --- | --- | --- |
| Install size | about 1.8 GB | about 250 MB |
| Background process, idle, small index | 153 MB | 32 MB |
| Peak memory, full index of about 7,000 chunks | 1,130 MB | 460 MB |
| Time for that index | about 3 h 25 min | about 1 h 45 min |
| Median search on it | 190–270 ms | 75 ms |

## Documentation

| Doc | Contents |
| --- | --- |
| [Getting started](docs/getting-started.md) | Full setup walkthrough, first project, MCP config |
| [CLI reference](docs/cli-reference.md) | All commands and flags |
| [MCP reference](docs/mcp-reference.md) | All tools, parameters, return values, error types |
| [Configuration](docs/configuration.md) | All env vars by category |
| [Daemon](docs/daemon.md) | Background daemon, HTTP API, pinned branches, autostart |
| [Search guard](docs/search-toll.md) | The Claude Code plugin's hook that steers issue searches to scrybe |
| [Troubleshooting](docs/troubleshooting.md) | Windows AV exclusions, Linux npm prefix, MCP repair |

## Known limitations

- **HTML / CSS / SCSS** and **Kotlin / PHP / Swift** fall back to sliding-window chunking — Tree-sitter
  grammars exist but these have no function/class boundaries wired up, so chunks are positional rather
  than semantic.

## Contributing

scrybe is a Rust project; everything is under `rust/`. See [CONTRIBUTING.md](CONTRIBUTING.md) for building from source and running the tests.

## License

MIT — see [LICENSE](LICENSE).
