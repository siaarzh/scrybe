# Changelog

All notable changes to this project will be documented in this file.
Follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/) and [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

### Fixed

- 1.0.0 refused to index or start its daemon in the default data directory ("refusing to write to …: this build only indexes a scratch data dir"), so it only worked with `SCRYBE_DATA_DIR` set to another folder. The default directory works again.

---

## [1.0.0] — 2026-12-18

scrybe is now a native program written in Rust, replacing the Node.js build. Everything you set up carries over: the same npm package `scrybe-cli`, the same `scrybe` command, the same MCP tool names, arguments and results, the same `SCRYBE_*` settings, and the same data directory and on-disk format. No reindex is needed, and MCP configs that run `npx -y scrybe-cli@latest mcp` keep working.

### Upgrading

- In this order: close your MCP clients (Claude Code, Cursor and so on), because a client still running 0.x can start a 0.x daemon again; run `scrybe daemon stop`; then upgrade with `npm install -g scrybe-cli@latest`, or let `npx scrybe-cli@latest` fetch 1.0 on the next start. On Windows a running daemon locks its files, so stopping it first matters for a global install. The next scrybe call or MCP session starts the 1.0 daemon. A 0.x daemon left running keeps serving 1.0 clients, which works but isn't the new server. Don't use `scrybe daemon restart` to switch: it runs the daemon in the foreground and doesn't return to the shell.
- If you set up the always-on service with `scrybe daemon install`, run `scrybe daemon install` again after upgrading. The old service entry points at the 0.x Node.js files and keeps starting the old daemon.
- If your data directory was last used by a scrybe older than 0.43, 1.0 refuses it with a message. Run `npx scrybe-cli@0.56 doctor` once to bring it up to date, then use 1.0.

### Going back

- `npx scrybe-cli@0.56` (or `npm install -g scrybe-cli@0.56`) opens the same data directory, including anything 1.0 indexed. Stop the 1.0 daemon first with `scrybe daemon stop`.

### Changed

- `scrybe-cli` is now a small launcher. npm also installs the one prebuilt binary package that matches your system, and the launcher runs it:
  - `scrybe-cli-linux-x64`
  - `scrybe-cli-linux-arm64`
  - `scrybe-cli-darwin-arm64`
  - `scrybe-cli-darwin-x64`
  - `scrybe-cli-windows-x64`
- Installing with `--omit=optional` or `--no-optional` leaves the binary out, and `scrybe` then stops with a message naming the missing package. Reinstall without that flag.
- Requirements: Node.js 18 or newer, only to run the launcher (0.56 needed 22.13). Linux needs glibc 2.35 or newer (Ubuntu 22.04, Debian 12 or later). macOS runs on Apple silicon and Intel, Windows on x64. An install takes about 250 MB on disk, against about 1.8 GB for 0.56.
- Memory and speed. Measured on one 16 GB Linux machine with the local `jina-embeddings-v2-base-code` model, one or two runs each, so expect different numbers on other machines:
  - Daemon on a small index (about 430 chunks): about 32 MB idle against 153 MB, and about 421 MB at its peak while indexing against 949 MB.
  - Full index of a repository of about 7,000 chunks: about 6,200 s against 12,400 s, with a peak of about 460 MB against 1,130 MB.
  - Search on that repository: median about 75 ms against 190–270 ms.
  - The process each MCP client starts is a native relay to the shared daemon, about 2–3 MB when the client starts it directly, against about 100 MB for 0.56's. An `npx` or `scrybe` npm-command entry also keeps npm's and Node's launcher processes running in front of the relay, so those clients save less than that.
- The local embedding model is unloaded after 5 minutes without use and loads again on the next search or index, which then takes about half a second longer. `SCRYBE_EMBED_IDLE_SECS` sets the wait in seconds; `0` keeps the model loaded.
- Local embedding runs in smaller passes: `SCRYBE_LOCAL_EMBED_TOKEN_BUDGET` now defaults to 1024 (was 4096). Searches made during a large local index wait about a second instead of several, and indexing peaks lower. Combined with the newer onnxruntime, vectors 1.0 stores differ slightly from 0.56's (cosine about 0.99), so result order past the first hit can change on chunks re-embedded by 1.0. Search quality measured the same; a full reindex makes every vector come from 1.0, but it isn't required.
- Indexing and search share one copy of the local model, and indexing no longer runs in a separate low-priority worker thread. The smaller passes above keep searches answering during a reindex, and the host brake and thread cap work as before. `SCRYBE_EMBED_WORKER` is ignored, and the daemon no longer keeps a second copy of the model.
- A relay and daemon of different versions now only print a warning and keep working; 0.x refused a different major version.
- `scrybe doctor` checks for the onnxruntime library shipped beside the binary instead of Node.js packages, and reports the Node.js version check as not applicable. `scrybe doctor --repair` no longer repairs a half-extracted `npx` install; reinstall instead.

### Added

- `SCRYBE_ORT_ARENA` controls onnxruntime's memory pool for the local model: unset returns it after each embedding call, `0` turns it off, `1` keeps it for the life of the process.

### Removed

- The local in-process reranker and `SCRYBE_RERANK_PROVIDER=local`. On the benchmarks run for this release it didn't improve results measurably and cost 14–30 s and over 3 GB of memory per search. Reranking through an HTTP provider (`SCRYBE_RERANK=true` with Voyage AI or `SCRYBE_RERANK_BASE_URL`) is unchanged.
- `scrybe mcp --legacy-in-process`. `scrybe mcp` always talks to the shared daemon.
- `SCRYBE_SCAN_CONCURRENCY` is ignored.

---

## [0.56.0] — 2026-12-09

### Changed

- With a local embedding model, indexing now runs in a background thread at the lowest CPU priority, so searches keep answering in milliseconds while a reindex runs. Before, a large local reindex could stall every search until the client gave up. The cost: once the daemon has indexed with a local model, it keeps a second copy of that model in memory until it restarts, roughly 250 MB for a small model and up to 700 MB for a large one. Set `SCRYBE_EMBED_WORKER=0` to index on the main thread instead.
- Background indexing with a local model uses at most half the CPU cores. A reindex you start yourself uses all of them until something else needs the CPU.
- Daemon jobs cut off by a restart are queued again when the daemon starts. A full build resumes where it stopped instead of starting over. Work that keeps getting interrupted is retried at most twice, then background triggers for it pause for 6 hours; a reindex you start yourself always runs. See `docs/daemon.md`.
- A reindex request that matches one already queued is merged into it and returns that job's id, so repeated triggers no longer pile up duplicates.
- The git-fetch and ticket pollers no longer wait for a job to start, so one slow job can't stall polling for other projects.
- The daemon prunes old finished job records at start and once a day.

### Added

- Indexing backs off by itself. It pauses when other programs need the CPU, memory runs low or the machine runs hot, and resumes on its own. A job holding too much memory is set aside until the next daemon start. `SCRYBE_HOST_BRAKE=0` turns this off, `scrybe index --no-brake` skips it for one run, and `SCRYBE_BRAKE_PARK_RSS_MB` sets the memory level.
- Jobs have a `paused` status with a reason (`cpu`, `memory` or `heat`) in `reindex_status`, `list_jobs` and `queue_status`. `index_ephemeral` and `scrybe index` now report an unfinished job as unfinished instead of as a success.
- `status` reports index coverage for each source and branch: complete, stale, building with a percentage, paused, interrupted or not indexed. `scrybe status --tree <project>:<source>` shows indexed and total files by folder.
- When a searched source or branch isn't fully indexed, search results carry a short second text block saying so. Searching a branch that was never indexed now says that instead of returning an empty list. Clients of the private `/mcp/rpc` endpoint get the note only if they send `X-Scrybe-Envelope: 1`.
- `list_branches` returns `full_build_incomplete`, the branches whose last full build didn't finish.
- `SCRYBE_INDEX_THREADS` caps how many CPU threads the local embedding model uses.

### Fixed

- A full rebuild of one branch no longer removes search results from the source's other indexed branches, such as pinned ones.
- A full build that dies part-way is no longer marked up to date on the next git-fetch poll. The branch is queued again to finish the job.

---

## [0.55.0] — 2026-12-07

### Added

- Forgejo and Gitea issues can be indexed as a ticket source: `--provider forgejo` with the instance URL and `owner/repo`. Issues, comments, labels, milestone and assignees are indexed, and later runs fetch only what changed.

---

## [0.54.2] — 2026-12-04

Re-release of 0.54.1, which never reached npm: that publish failed and no package was produced. The code is identical to 0.54.1 — see the 0.54.1 entry in `CHANGELOG.md` for what it contains. If you are on 0.54.0, install 0.54.2 to pick it up.

---

## [0.54.1] — 2026-11-26

### Security

- On Linux, the daemon no longer inherits every environment variable of the process that started it, only what scrybe and its runtime need plus the variables your config references as `${VAR}`; add others with the new `SCRYBE_DAEMON_ENV_PASSTHROUGH`. A running daemon doesn't pick up a variable you reference for the first time unless its name starts with `SCRYBE_`: list it in `SCRYBE_DAEMON_ENV_PASSTHROUGH` or `<DATA_DIR>/.env`, or rename it, then run `scrybe daemon stop`; `scrybe source add` and `scrybe source update` warn when this applies. Its environment values also no longer appear in `systemctl --user show` or `cat`, except in one fallback `docs/daemon.md` describes.

### Fixed

- Jobs left `running` or `queued` by a daemon that died are now closed whenever a daemon starts (`interrupted`, or `cancelled` for removed projects), except on a data dir that can't be locked, where another daemon might still own them. A job running at that moment in a separate CLI or MCP process that works without the daemon shows as `interrupted` until it finishes. Before, this cleanup ran only once, on upgrade, so stale jobs piled up in `list_jobs` and `queue_status`.

---

## [0.54.0] — 2026-11-09

### Added

- The local provider now offers `jinaai/jina-embeddings-v2-base-code` (768 dimensions), a code-trained model that runs on your machine. Add it as a local preset and reindex to use it. It understands English and code only, so searches written in other languages do worse than with the default model. See `docs/configuration.md` for the trade-offs.

### Security

- The image library pulled in by the local embedding stack (`sharp`) is now forced to 0.35.5, which bundles a patched librsvg (CVE-2026-96889). scrybe never decodes images, so the vulnerable code wasn't reachable, but installs no longer ship it. The older copy also downloaded native binaries during `npm install`; the new one doesn't, so about 45 helper packages drop out of the install.

---

## Older releases

For releases v0.53.2 and earlier, see [GitHub Releases](https://github.com/siaarzh/scrybe/releases) (auto-generated from git tags).

---

[Unreleased]: https://github.com/siaarzh/scrybe/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/siaarzh/scrybe/compare/v0.56.0...v1.0.0
[0.56.0]: https://github.com/siaarzh/scrybe/compare/v0.55.0...v0.56.0
[0.55.0]: https://github.com/siaarzh/scrybe/compare/v0.54.2...v0.55.0
[0.54.2]: https://github.com/siaarzh/scrybe/compare/v0.54.1...v0.54.2
[0.54.1]: https://github.com/siaarzh/scrybe/compare/v0.54.0...v0.54.1
[0.54.0]: https://github.com/siaarzh/scrybe/compare/v0.53.2...v0.54.0
