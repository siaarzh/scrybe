# Changelog

All notable changes to this project will be documented in this file.
Follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/) and [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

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

## [0.53.2] — 2026-10-18

### Changed

- Calling `search_code` on a project that only has knowledge sources now fails with a message that names `search_knowledge`, and `search_knowledge` on a code-only project names `search_code`. Before, the error only said what was missing. The `error_type` is unchanged.

---

## Older releases

For releases v0.53.1 and earlier, see [GitHub Releases](https://github.com/siaarzh/scrybe/releases) (auto-generated from git tags).

---

[Unreleased]: https://github.com/siaarzh/scrybe/compare/v0.56.0...HEAD
[0.56.0]: https://github.com/siaarzh/scrybe/compare/v0.55.0...v0.56.0
[0.55.0]: https://github.com/siaarzh/scrybe/compare/v0.54.2...v0.55.0
[0.54.2]: https://github.com/siaarzh/scrybe/compare/v0.54.1...v0.54.2
[0.54.1]: https://github.com/siaarzh/scrybe/compare/v0.54.0...v0.54.1
[0.54.0]: https://github.com/siaarzh/scrybe/compare/v0.53.2...v0.54.0
[0.53.2]: https://github.com/siaarzh/scrybe/compare/v0.53.1...v0.53.2
