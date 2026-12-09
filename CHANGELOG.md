# Changelog

All notable changes to this project will be documented in this file.
Follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/) and [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

### Added

- `status` reports index coverage for each source and branch: complete, stale, building with percent, paused with reason, interrupted, or not indexed.
- `status` accepts an optional `tree` parameter, and `scrybe status --tree <project>:<source> [--branch] [--depth]` shows indexed and total files by folder plus missing files.
- Search results carry a short second text block naming any searched source or branch that is still building, paused, interrupted, behind or not indexed (none when the index is complete); searching a branch that was never indexed now says so instead of returning a silent empty list. Clients of the private `/mcp/rpc` endpoint receive it only after sending the `X-Scrybe-Envelope: 1` header; without the header the result is the plain array, so older clients are unaffected.
- `SCRYBE_INDEX_THREADS` caps how many CPU threads the local embedding model uses.
- Indexing backs off by itself: it pauses when other programs need the CPU, memory runs low or the machine runs hot, and resumes on its own (a long CPU-only pause still lets one small batch through every 10 minutes). A job that holds too much memory is parked and picked up again after the daemon restarts. `SCRYBE_HOST_BRAKE=0` or `scrybe index --no-brake` turns this off; `SCRYBE_BRAKE_PARK_RSS_MB` sets the parking level.
- Jobs have a `paused` status, with the reason (`cpu`, `memory` or `heat`), shown in `reindex_status`, `list_jobs` and `queue_status`; `index_ephemeral` returns `status: "paused"` and `pause_reason`, or `"deferred_memory"`, `"interrupted"`, `"queued"` or `"running"` with a message, instead of reporting an unfinished job as a success. `scrybe index` stops waiting and exits non-zero when its job is set aside for memory or interrupted. A paused job still counts as active work, so the daemon is not shut down for being idle. Per-job progress (files total and done, chunks embedded) is kept in the job record and survives a restart.

### Changed

- Background indexing with the local model uses at most half the CPU cores, and fewer while other programs are busy; a reindex you start yourself (`scrybe index`, the `reindex_*` and `index_ephemeral` tools) uses all cores until something else needs them.
- With a local embedding model, indexing runs in a background thread at the lowest CPU priority, so searches stay fast while indexing. The cost: once indexing has run, the daemon keeps a second copy of each local model indexing has used in memory for the rest of its life, roughly 250–700 MB per model. `SCRYBE_EMBED_WORKER=0` avoids it by indexing in the main thread. The thread's priority is set when the daemon first indexes: lowest unless `SCRYBE_HOST_BRAKE=0`; `scrybe index --no-brake` lifts the pauses and the thread cap for one run but not that priority. If the thread crashes, the jobs using it fail and the daemon indexes in the main thread until it restarts.
- Daemon jobs interrupted by a restart, and jobs parked for memory, are queued again when the daemon starts, in their original mode; a full build is resumed per source, so a source it had already wiped comes back as an incremental run that picks up where it stopped and a source it had finished is not run again. Work interrupted again and again is re-queued at most twice, after which background triggers for it (file and `.git` watchers, git hooks, git-fetch and ticket pollers, the rebuild after a model change) are dropped for 6 hours or until a run of that source and branch finishes, with one log line per piece of work; a reindex you start yourself (`scrybe index`, the `reindex_*` tools, `scrybe daemon refresh`, the ignore wizard, `add_source`, `init`) always runs. `POST /kick` takes `manual: true` for a request a person started and answers `quarantined: true` when it drops one. Parking for memory does not count toward that limit. A whole-project full request that never started is closed, not re-queued. A daemon shutdown no longer waits for paused jobs; the next start re-queues them. Jobs run by a separate CLI or MCP process are not re-queued.
- A reindex request that matches one already queued for the same project, source, branch and git ref is merged into it and returns that job's id, so repeated triggers no longer pile up duplicate jobs.
- The git-fetch and ticket pollers no longer wait for a job to start, so one slow job can't stall polling for other projects. The git-fetch poller no longer queues a second run behind a full build that is still running or paused.
- The daemon prunes old finished job records at start and once a day.
- Index coverage reuses its git lookups for 5 seconds, so a burst of searches does not start git each time.
- `list_branches` returns `full_build_incomplete`: the branches whose last full build hasn't finished, so their results may be partial.

### Fixed

- A full rebuild of one branch no longer removes search results from the other indexed branches of that source, such as pinned branches.
- A full build that dies part-way is no longer marked up to date on the next git-fetch poll; the branch is queued for another run, which finishes what the dead one left.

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

## [0.53.1] — 2026-09-30

### Security

- Updated `hono`, `@hono/node-server`, `qs`, `fast-uri` and `ip-address` to pick up upstream security fixes. Upgrading is recommended.

### Changed

- Updated `@lancedb/lancedb` to 0.37.1. Existing indexes open, search and accept new chunks without a reindex.
- Updated the `openai` client to 7.x. It now keeps full dimensions when an OpenAI-compatible server answers a default request with a plain number array, so those servers no longer need `encoding_format: "float"` to avoid truncated vectors. The setting still works.

---

## Older releases

For releases v0.53.0 and earlier, see [GitHub Releases](https://github.com/siaarzh/scrybe/releases) (auto-generated from git tags).

---

[Unreleased]: https://github.com/siaarzh/scrybe/compare/v0.55.0...HEAD
[0.55.0]: https://github.com/siaarzh/scrybe/compare/v0.54.2...v0.55.0
[0.54.2]: https://github.com/siaarzh/scrybe/compare/v0.54.1...v0.54.2
[0.54.1]: https://github.com/siaarzh/scrybe/compare/v0.54.0...v0.54.1
[0.54.0]: https://github.com/siaarzh/scrybe/compare/v0.53.2...v0.54.0
[0.53.2]: https://github.com/siaarzh/scrybe/compare/v0.53.1...v0.53.2
[0.53.1]: https://github.com/siaarzh/scrybe/compare/v0.53.0...v0.53.1
