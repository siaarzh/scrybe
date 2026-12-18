# Troubleshooting

## Windows + antivirus (slow indexing / `git status`)

Windows real-time AV scanning (Defender, Malwarebytes, others) can significantly slow scrybe because its
I/O profile — many small `.lance` fragment writes, frequent `git status` calls over indexed repos — is
worst-case for on-access scanning.

`scrybe doctor` detects AV products and their state and emits actionable warnings with remediation steps.

### Windows Defender — add DATA_DIR to the exclusion list

Run in an **elevated** PowerShell window (right-click → "Run as administrator"):

```powershell
Add-MpPreference -ExclusionPath "$env:LOCALAPPDATA\scrybe"
```

Verify / roll back:

```powershell
(Get-MpPreference).ExclusionPath
Remove-MpPreference -ExclusionPath "$env:LOCALAPPDATA\scrybe"
```

> If you installed scrybe with a custom `SCRYBE_DATA_DIR`, substitute that path for `$env:LOCALAPPDATA\scrybe`.

### Malwarebytes — add DATA_DIR to the allow list

Malwarebytes has no command-line API for allow-list management. Add the folder manually:

1. Open **Malwarebytes** → **Settings** → **Allow List**
2. Click **Add** → **Allow a Folder**
3. Browse to your DATA_DIR (`%LOCALAPPDATA%\scrybe` by default) and confirm

Then suppress the `scrybe doctor` warning by setting this in your DATA_DIR `.env` (or as a system env var):

```
SCRYBE_DOCTOR_AV_MBAM_VERIFIED=1
```

### Indexed repo folders — trade-off

AV scanning also applies to your indexed repo directories. Excluding them can speed up `git status` and
shell-open times, but it's a **security trade-off** — excluded paths are not scanned by real-time
protection. This is your call; `scrybe doctor` only surfaces an informational tip, it doesn't prescribe.

```powershell
# Replace with your actual repo path
Add-MpPreference -ExclusionPath "C:\path\to\your\repo"
```

**Known AV limitations:**

- **Malwarebytes allow-list**: no public API to read it, so `scrybe doctor` can't verify the exclusion —
  acknowledge manually with `SCRYBE_DOCTOR_AV_MBAM_VERIFIED=1`.
- **Other AV products** (Norton, Bitdefender, Kaspersky, etc.): not detected — consult their docs.
- **Corporate EDR / managed endpoints**: exclusions may require IT admin involvement; scrybe can't automate this.

## Linux — `npm install -g` fails with `EACCES`

If your Node came from `apt`/`dnf`/`snap`, the global npm prefix is usually root-owned. Point npm at a user-writable location:

```bash
mkdir -p ~/.npm-global
npm config set prefix ~/.npm-global
echo 'export PATH=~/.npm-global/bin:$PATH' >> ~/.bashrc
source ~/.bashrc
```

`scrybe doctor` warns if the prefix is still not writable after installation.

## `scrybe: the scrybe-cli-<platform> package is missing`

The `scrybe-cli` package runs a prebuilt binary that npm installs as an optional dependency. It is missing when npm ran with `--omit=optional` or `--no-optional` (or `optional=false` in `.npmrc`), or when an `npx` download was cut off. Reinstall without that setting: `npm install -g scrybe-cli`, or for `npx` run `npx -y scrybe-cli@latest --version` once in a terminal, then reconnect.

## `scrybe: there is no build for <platform>`

Prebuilt binaries exist for Linux x64 and arm64, macOS (Apple silicon and Intel) and Windows x64. On anything else, build from source (see [CONTRIBUTING.md](../CONTRIBUTING.md)).

## Linux — scrybe won't start: `GLIBC_2.xx not found`

The Linux binary needs glibc 2.35 or newer: Ubuntu 22.04, Debian 12 or later. Older distributions can keep using `npx scrybe-cli@0.56`.

## Data directory refused: "last used by scrybe older than v0.43"

1.0 doesn't carry the upgrade steps for data directories from before v0.43. Run `npx scrybe-cli@0.56 doctor` once to bring the directory up to date, then use 1.0 again.

## After upgrading, MCP clients still talk to the old daemon

A daemon started by an earlier version keeps running until it is stopped, and the relay only warns about the version difference. Close your MCP clients, run `scrybe daemon stop`, and the next call starts the new daemon. If you use the always-on service, run `scrybe daemon install` again; the old entry starts the old version.

## After `scrybe migrate`: restart the daemon

A migration drops and recreates LanceDB tables; a running daemon can hold table handles from before and hit `Not found: ...lance` errors on the next search. Run `scrybe daemon stop`; the next call starts a fresh one. CLI search is unaffected (each invocation is a fresh process).
