# Contributing

## Before you start

If you're planning a new feature or a behaviour change, please open an issue first so the design can be agreed before code is written. You don't need one for a typo fix, an obvious bug fix, or a small documentation correction — just send the pull request.

## Where the code lives

From 1.0, scrybe is written in Rust. Everything is under `rust/`, one Cargo workspace:

| Path | What it is |
|---|---|
| `rust/src/` | The `scrybe-rs` binary: command line, daemon (HTTP server, job queue, watchers, pollers), indexing, chunking, embedding, search, storage, onboarding and `doctor`. One module per area. |
| `rust/relay/` | `scrybe-relay`, the small process an MCP client starts (`scrybe mcp`). It carries tool calls to the shared daemon and starts the daemon when it is missing. Also built into `scrybe-rs` as a library. |
| `rust/contract/` | The contract suite: black-box tests that drive a build through MCP and the command line. See its `README.md`. |
| `rust/npm/assemble.mjs` | Lays out the npm packages: the `scrybe-cli` launcher and one package per platform holding the binaries. |
| `rust/vendor/tokenizers/` | A vendored copy of the `tokenizers` crate with a smaller in-memory vocabulary. |
| `plugins/scrybe/` | The Claude Code plugin (skills and the search guard hook, plain Node.js). |
| `plugins/tests/` | Tests for the plugin's search guard. |

The 0.x TypeScript build is gone from this branch; its last release is the `v0.56.0` tag.

## Building

You need:

- Rust 1.92 or newer (`rustup toolchain install stable`).
- `protoc`, the Protocol Buffers compiler, which LanceDB's build needs (`apt install protobuf-compiler`, `brew install protobuf`, or `choco install protoc`).
- Node.js 22 to run the contract suite.

```bash
cd rust
cargo build --release --workspace --bins
```

The binaries land in `rust/target/release/` (`scrybe-rs` and `scrybe-relay`). The first build compiles LanceDB, onnxruntime bindings and the tree-sitter grammars and takes a while; `.cargo/config.toml` limits it to two parallel jobs so it doesn't swamp a small machine (set `CARGO_BUILD_JOBS` to change that). By default the build downloads and links a static onnxruntime. The release packages for Linux and Intel Macs instead build with `--features ort-dynamic` and ship Microsoft's onnxruntime library beside the binary; such a build finds it there or through `ORT_DYLIB_PATH`.

Point a scratch data directory at a build you're testing so it never touches your real index:

```bash
SCRYBE_DATA_DIR=/tmp/scrybe-dev SCRYBE_NO_AUTO_DAEMON=1 rust/target/release/scrybe-rs status
```

## Running tests

Unit tests:

```bash
cd rust
cargo test --workspace --lib --bins
```

Contract suite, against a debug or release build:

```bash
T=$(pwd)/rust/target/debug
SCRYBE_CONTRACT_BUILD=rust \
SCRYBE_CONTRACT_SERVER="[\"$T/scrybe-rs\",\"serve\"]" \
SCRYBE_CONTRACT_CLI="[\"$T/scrybe-rs\"]" \
SCRYBE_CONTRACT_RELAY="[\"$T/scrybe-relay\"]" \
node --test rust/contract/contract.test.mjs
```

The suite uses a throwaway git repo, a throwaway data directory and a fake embedding endpoint, so it needs no model download and no network. It is large; on a small machine run the part you changed with `--test-name-pattern`. A few tests skip when an optional input is missing (see `rust/contract/README.md`).

Plugin tests, which need only Node.js:

```bash
npm run test:plugin
```

Tests that change behaviour a user can see belong in the contract suite; pure logic (chunk ids, ranking, parsing) gets a unit test next to the code.

## CI

Three GitHub Actions workflows run on pushes:

- **Rust** builds in debug mode and runs the unit tests and the contract suite on Linux, Windows and macOS.
- **Rust package** builds the release binaries for every platform (Linux in an Ubuntu 22.04 container, failing if a binary needs a newer glibc), packs and unpacks each into an empty folder, downloads the real model, indexes and searches a small repo, runs the contract suite on the unpacked copy, then assembles the npm packages and installs them on each system. The Intel Mac job is the slow one, about two and a half hours.
- **Plugin** runs the search guard tests on Linux, Windows and macOS.

Releases are described in [RELEASING.md](RELEASING.md).
