# Changelog

All notable changes to this project will be documented in this file.
Follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/) and [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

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

## [0.53.0] — 2026-09-30

### Added

- Custom embedding presets accept `encoding_format: "float"`, for OpenAI-compatible servers that return plain number arrays instead of base64. It's `--encoding-format float` when creating a preset from the CLI, and an encoding field on the MCP setup tools. Custom setup now probes the dimensions and float output itself, so you don't have to guess them.

### Fixed

- A search across several sources that share an embedding setup now embeds the query once, not once per source.
- `status` and `doctor` report the embedding preset each project is actually assigned. A missing credential variable no longer hides the model details, and it's reported separately from a malformed configuration.
- Provider validation requests the same encoding the runtime uses. A bad float reply now reports an encoding error instead of suggesting the wrong dimensions. Migrating a legacy custom endpoint selects float output.
- Adding a preset under a name that already exists is rejected, instead of silently dropping that preset's hand-written settings.

---

---

## Older releases

For releases v0.52.0 and earlier, see [GitHub Releases](https://github.com/siaarzh/scrybe/releases) (auto-generated from git tags).

---

[Unreleased]: https://github.com/siaarzh/scrybe/compare/v0.54.2...HEAD
[0.54.2]: https://github.com/siaarzh/scrybe/compare/v0.54.1...v0.54.2
[0.54.1]: https://github.com/siaarzh/scrybe/compare/v0.54.0...v0.54.1
[0.54.0]: https://github.com/siaarzh/scrybe/compare/v0.53.2...v0.54.0
[0.53.2]: https://github.com/siaarzh/scrybe/compare/v0.53.1...v0.53.2
[0.53.1]: https://github.com/siaarzh/scrybe/compare/v0.53.0...v0.53.1
[0.53.0]: https://github.com/siaarzh/scrybe/compare/v0.52.0...v0.53.0
