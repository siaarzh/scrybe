# Release Process

Scrybe follows [Semantic Versioning](https://semver.org/):

- **PATCH** `x.y.Z` — bug fixes, doc corrections, internal refactors with no behavior change
- **MINOR** `x.Y.0` — new features, new env vars, new MCP tools (backwards compatible)
- **MAJOR** `X.0.0` — breaking changes (renamed/removed env vars, changed MCP tool signatures, data migration required)

---

## What a release publishes

Pushing a tag `vX.Y.Z` starts one workflow that:

1. Builds the release binaries for each platform: Linux x64, Linux arm64, macOS on Apple silicon, macOS on Intel and Windows x64.
2. Checks each packed build on its own system (fresh folder, real model download, index, search, contract suite).
3. Publishes the platform packages (`scrybe-cli-linux-x64`, `scrybe-cli-linux-arm64`, `scrybe-cli-darwin-arm64`, `scrybe-cli-darwin-x64`, `scrybe-cli-windows-x64`), then `scrybe-cli` last, because its `optionalDependencies` pin those exact versions. A package already at that version is skipped, so a failed run can be re-run.
4. Creates the GitHub release from the version's `CHANGELOG.md` section.

The whole run takes about 2.5 hours; the Intel Mac build is the slow one. Publishing is keyless: npm trusts this repository's workflow through a trusted publisher on each package, and no npm token exists in the repository.

---

## Steps to release

1. **Update `CHANGELOG.md`**
   - Move items from `[Unreleased]` into a new `[x.y.z] — YYYY-MM-DD` section
   - Add the new version to the comparison links at the bottom
   - The file keeps the last six releases; drop the oldest section and its link, and update the "Older releases" line, since every tag already has a GitHub release

2. **Bump the version in four places**, all to the same `x.y.z`:
   - `rust/Cargo.toml` (`version`)
   - `rust/relay/Cargo.toml` (`version`)
   - `rust/src/config.rs` (`VERSION`)
   - `package.json` (`version`)

   Then run `cargo build` in `rust/` once so `Cargo.lock` picks up the new versions.

3. **Commit**
   ```bash
   git add CHANGELOG.md package.json rust/Cargo.toml rust/relay/Cargo.toml rust/Cargo.lock rust/src/config.rs
   git commit -m "Release vX.Y.Z"
   ```

4. **Tag and push**
   ```bash
   git tag vX.Y.Z
   git push && git push --tags
   ```

5. **Watch the run.** A publish shows up in the registry a few minutes after npm accepts it, so check `npm view scrybe-cli version` after the run is green rather than during it.

---

## Adding a platform package

npm only lets a workflow publish to a package that already exists and has a trusted publisher, so a new platform package (for example the first release that ships `scrybe-cli-linux-arm64`) needs a one-time manual step before its first tagged release:

1. Publish a placeholder version `0.0.0-init` of the package by hand, with the maintainer's own npm login.
2. On npmjs.com, in that package's settings, add a trusted publisher: repository `siaarzh/scrybe`, workflow `publish.yml`, with "npm publish" allowed.
3. Push the release tag within 2 days. A trusted-publisher entry that has no successful publish through it within 2 days of being saved expires, and must then be created again.

If a platform package doesn't exist yet when the tag is pushed, the workflow fails with an error naming it instead of publishing a `scrybe-cli` that points at a missing package.

---

## What goes in CHANGELOG

Every user-visible change gets an entry under `[Unreleased]` as it lands:

- **Added** — new features, new env vars, new MCP tools or CLI commands
- **Changed** — changed behavior of existing features
- **Fixed** — bug fixes
- **Removed** — removed features or env vars
- **Deprecated** — features scheduled for removal

Internal refactors (renaming internal functions, reformatting code) do not need entries unless they affect the public CLI/MCP interface or `.env` config.
