<p align="center">
  <img src="assets/banner-1536x512.png" alt="scrybe: code memory for AI agents" width="100%">
</p>

<p align="center">
  <a href="https://www.npmjs.com/package/scrybe-cli"><img src="https://img.shields.io/npm/v/scrybe-cli" alt="npm version"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-yellow.svg" alt="License: MIT"></a>
</p>

**Let your coding agent search your code and your issue tracker by meaning, on your own machine.**

scrybe indexes your repositories and their GitHub, GitLab or Forgejo issues, and gives Claude Code, Cursor and other MCP clients tools to search them. There's a command line too.

- It runs on your machine and needs no account or API key. scrybe doesn't send your code anywhere, though your agent still passes the results it reads to its own model provider, like any file it opens. If you'd rather use Voyage AI, OpenAI or your own embedding endpoint, you can.
- It's a single program written in Rust with the database (LanceDB) built in, so there's nothing else to run.
- All your clients share one background process and one index.
- While a client is open, changed files are indexed again within seconds. Indexing pauses when other programs need the machine.

## Quick start

```bash
npx scrybe-cli@latest init
```

The wizard downloads the embedding model (about 120 MB, once), finds your repositories, builds the first index and adds scrybe to your MCP client. Restart the client, then ask it something like:

> How does login work in this project?
>
> Has anyone reported uploads failing on slow connections?

The second question only works once your issue tracker is connected, which takes a read-only access token (see [Knowledge sources](#knowledge-sources)).

The first index runs on your CPU and can take hours for a large repository on a small machine. Later runs only touch files that changed.

You need Node.js 18 or newer (it only runs the npm launcher), about 250 MB of disk space, and one of these systems:

| System | Versions |
| --- | --- |
| Linux, x64 or arm64 | glibc 2.35 or newer: Ubuntu 22.04, Debian 12 or later |
| macOS | Apple silicon or Intel |
| Windows | x64 |

The program itself comes as an optional npm dependency, so don't install with `--omit=optional` or `--no-optional`.

## Why not just let the agent grep?

For exact names, or in a small repository, grep is usually enough. scrybe helps when you don't know which words the code uses, or when the answer is in an old issue that describes the problem differently.

Take the question "How does incremental reindex decide which files changed?" about scrybe's own code. `grep "files changed"` finds nothing under `rust/src`, because the phrase isn't there. scrybe finds the lines in `rust/src/index.rs` that compare each file's stored hash with its current one.

The default model handles about 100 languages, so you can ask in Russian or Chinese and find English code. If you search in English, [the code model](#embedding-models) may suit you better.

## Connect an MCP client

`scrybe init` does this for you. To do it by hand:

1. Install scrybe globally:

   ```bash
   npm install -g scrybe-cli
   ```

2. Add it to your client's MCP servers (`~/.claude.json` for Claude Code):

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

3. Restart the client and ask it to add your repository to scrybe and index it, or use the [command line](#cli).

Without a global install, use `"command": "npx", "args": ["-y", "scrybe-cli@latest", "mcp"]`, and write `npx scrybe-cli@latest` wherever these docs say `scrybe`.

If you use an issue tracker or a hosted embedding provider, put the token or key in the `.env` file in scrybe's data folder. `scrybe doctor` shows where that is.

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

- Code is split along functions, classes and methods with [Tree-sitter](https://tree-sitter.github.io) (TypeScript, TSX, JS, JSX, C#, Vue, Python, Go, Ruby, Rust, Java). Other languages are split into overlapping blocks of lines.
- Each search combines keyword matching (BM25) with vector search and merges the two rankings. Large tables get a vector index, built in the background.
- Results can be re-scored by a [reranking provider](docs/configuration.md#reranking) such as Voyage `rerank-2.5`. This is off by default.

scrybe keeps its data in `~/.local/share/scrybe/` on Linux, `%LOCALAPPDATA%\scrybe\scrybe\` on Windows and `~/Library/Application Support/scrybe/` on macOS. Settings are in [docs/configuration.md](docs/configuration.md).

## Knowledge sources

`search_knowledge` searches issues and their comments from GitHub, GitLab and Forgejo. After the first run, scrybe fetches only the issues that changed.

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

`${VAR}` is read from the environment or `.env` on each fetch, so the token itself isn't stored with the source.

## Embedding models

These two models run locally, without an API key:

| Model | Good for | Trade-off |
| --- | --- | --- |
| `multilingual-e5-small` (default) | Searching in about 100 languages | Not trained on code |
| `jina-embeddings-v2-base-code` | Searching code in English. It's trained on code and found better matches in our tests, which were small | Indexes about 2.4 times slower, and does poorly when you search in other languages |

If your agent searches in English, as Claude Code usually does, the second one is worth trying: [how to switch](docs/configuration.md#choosing-a-local-model).

To use Voyage AI, OpenAI or any OpenAI-compatible endpoint instead, run `scrybe init` again, or add a preset and assign it:

```bash
echo 'SCRYBE_VOYAGE_API_KEY=pa-...' >> ~/.local/share/scrybe/.env   # Linux path; `scrybe doctor` shows yours
scrybe model preset add voyage-code --provider voyage --model voyage-code-3 --credentials '${SCRYBE_VOYAGE_API_KEY}'
scrybe model assign --code voyage-code
scrybe model switch --source-type code                             # rebuilds every code index with the new model
```

Changing the model means a full reindex. Code and issues can use different models. See [docs/configuration.md](docs/configuration.md).

## CLI

A project groups sources, and a source is one thing to index: a code repository or an issue tracker.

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

The daemon (the shared background process) starts on the first tool call and stops when no client is left. To keep indexing between sessions, install it as a service:

```bash
scrybe daemon install                     # per-user autostart (no admin)
scrybe hook install -P myrepo             # opt-in: git commit/checkout/merge → instant reindex
scrybe branch pin -P myrepo main dev      # index branches beyond current HEAD
```

Architecture, autostart, and pinned branches: [docs/daemon.md](docs/daemon.md).

## Upgrading & uninstalling

- **Global install:** exit Claude Code and other MCP clients first, then `scrybe daemon stop --force && npm install -g scrybe-cli@latest`. The `--force` matters because a plain `daemon stop` exits non-zero while the daemon finishes an in-flight reindex, and `&&` would then skip the upgrade.
- **npx users:** new sessions pick up the latest version. Run `scrybe daemon stop` (or `npx scrybe-cli@latest daemon stop`) so the next session starts the new daemon.
- **Always-on service:** run `scrybe daemon install` again after an upgrade.
- **Upgrading from 0.x:** see [below](#what-changed-in-10). Going back is `npx scrybe-cli@0.56`, which opens the same data directory.
- **Uninstall:** `scrybe uninstall` removes the daemon, MCP entries, git-hook blocks and data folder, and backs up the config files it edits. Then run `npm uninstall -g scrybe-cli`.

### What changed in 1.0

1.0 is a rewrite of the Node.js version in Rust. Commands, tool names, the index on disk and all but a few settings stayed the same, so you don't need to reindex. Stop the old daemon before upgrading (steps in the [1.0.0 release notes](https://github.com/siaarzh/scrybe/releases/tag/v1.0.0)).

Measured on an Intel N100 mini PC (16 GB, Linux) with one or two runs each, so your numbers will differ. The runs used `jina-embeddings-v2-base-code`, which is slower to index than the default. A chunk is about one function.

| | 0.56 (Node.js) | 1.0 (Rust) |
| --- | --- | --- |
| Install size | about 1.8 GB | about 250 MB |
| Background process, idle, small index | 153 MB | 32 MB |
| Peak memory, full index of about 7,000 chunks | 1,130 MB | 460 MB |
| Time for that index | about 3 h 25 min | about 1 h 45 min |
| Median search on it | 190 to 270 ms | 75 ms |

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

HTML, CSS, SCSS, Kotlin, PHP and Swift files are split into blocks of lines, so a result may start or end in the middle of a function.

## Contributing

The code is under `rust/`. [CONTRIBUTING.md](CONTRIBUTING.md) covers building it and running the tests.

## License

[MIT](LICENSE)
