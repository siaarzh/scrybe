// Lays out the npm packages for the native build: a small `scrybe-cli` package whose `scrybe` command starts the
// right binary, and one package per platform holding that binary, which npm installs only on a matching system.
// Usage: node assemble.mjs --version <v> --out <dir> [--license <file>] <platform>=<folder holding the binaries> ...
//   platform is one of linux-x64, darwin-arm64, darwin-x64, win32-x64; its folder holds the binaries and
//   THIRD-PARTY-NOTICES.txt. Writes <out>/<package>/ for each; run
//   `npm pack` in each to get the tarballs. Nothing is published.
import { copyFileSync, mkdirSync, readdirSync, rmSync, statSync, writeFileSync, chmodSync } from "node:fs";
import { join } from "node:path";

export const PLATFORMS = {
  "linux-x64": { os: "linux", cpu: "x64", exe: "" },
  "darwin-arm64": { os: "darwin", cpu: "arm64", exe: "" },
  "darwin-x64": { os: "darwin", cpu: "x64", exe: "" },
  "win32-x64": { os: "win32", cpu: "x64", exe: ".exe" },
};
export const packageName = (platform) => `scrybe-cli-${platform}`;
export const NOTICES = "THIRD-PARTY-NOTICES.txt";

const COMMON = {
  license: "MIT",
  repository: { type: "git", url: "https://github.com/siaarzh/scrybe.git" },
  homepage: "https://github.com/siaarzh/scrybe#readme",
};

// The launcher: finds the platform package npm installed and runs its binary with the same arguments.
const LAUNCHER = `#!/usr/bin/env node
"use strict";
const { spawnSync } = require("node:child_process");
const { dirname, join } = require("node:path");

const PACKAGES = ${JSON.stringify(Object.fromEntries(Object.entries(PLATFORMS).map(([p, v]) => [`${v.os} ${v.cpu}`, packageName(p)])), null, 2)};
const name = PACKAGES[\`\${process.platform} \${process.arch}\`];
if (!name) {
  console.error(\`scrybe: there is no build for \${process.platform} \${process.arch}.\`);
  process.exit(1);
}
let dir;
try {
  dir = dirname(require.resolve(\`\${name}/package.json\`));
} catch {
  console.error(\`scrybe: the \${name} package is missing. Reinstall scrybe-cli with optional dependencies allowed (no --omit=optional or --no-optional).\`);
  process.exit(1);
}
const exe = join(dir, "bin", process.platform === "win32" ? "scrybe-rs.exe" : "scrybe-rs");
const result = spawnSync(exe, process.argv.slice(2), { stdio: "inherit", windowsHide: true });
if (result.error) {
  console.error(\`scrybe: could not start \${exe}: \${result.error.message}\`);
  process.exit(1);
}
if (result.signal) process.kill(process.pid, result.signal);
process.exit(result.status ?? 1);
`;

function writeJson(path, value) {
  writeFileSync(path, JSON.stringify(value, null, 2) + "\n");
}

export function assemble({ version, out, license, builds }) {
  rmSync(out, { recursive: true, force: true });
  mkdirSync(out, { recursive: true });
  const written = [];
  for (const [platform, from] of Object.entries(builds)) {
    const p = PLATFORMS[platform];
    if (!p) throw new Error(`unknown platform ${platform}; expected one of ${Object.keys(PLATFORMS).join(", ")}`);
    const dir = join(out, packageName(platform));
    const bin = join(dir, "bin");
    mkdirSync(bin, { recursive: true });
    for (const required of [`scrybe-rs${p.exe}`, `scrybe-relay${p.exe}`, NOTICES]) {
      if (!statSync(join(from, required), { throwIfNoEntry: false })?.isFile()) throw new Error(`${platform}: ${required} is not in ${from}`);
    }
    // The binaries and anything shipped beside them (a shared onnxruntime library and its licence).
    for (const f of readdirSync(from)) {
      if (!statSync(join(from, f)).isFile()) continue;
      if (f === NOTICES) {
        copyFileSync(join(from, f), join(dir, f));
        continue;
      }
      copyFileSync(join(from, f), join(bin, f));
      if (!p.exe && (f === "scrybe-rs" || f === "scrybe-relay")) chmodSync(join(bin, f), 0o755);
    }
    if (license) copyFileSync(license, join(dir, "LICENSE"));
    writeJson(join(dir, "package.json"), {
      name: packageName(platform),
      version,
      description: `The scrybe binary for ${p.os} ${p.cpu}. Install scrybe-cli instead; it picks this up on its own.`,
      ...COMMON,
      os: [p.os],
      cpu: [p.cpu],
      files: ["bin/", "LICENSE", NOTICES],
      preferUnplugged: true,
    });
    writeFileSync(join(dir, "README.md"), `# ${packageName(platform)}\n\nThe native scrybe binary for ${p.os} ${p.cpu}. Install \`scrybe-cli\`, which depends on this package and runs it.\n`);
    written.push(packageName(platform));
  }
  const root = join(out, "scrybe-cli");
  mkdirSync(join(root, "bin"), { recursive: true });
  writeFileSync(join(root, "bin", "scrybe.js"), LAUNCHER);
  chmodSync(join(root, "bin", "scrybe.js"), 0o755);
  if (license) copyFileSync(license, join(root, "LICENSE"));
  writeJson(join(root, "package.json"), {
    name: "scrybe-cli",
    version,
    description: "Self-hosted semantic code search with MCP",
    ...COMMON,
    bin: { scrybe: "bin/scrybe.js" },
    files: ["bin/", "LICENSE"],
    engines: { node: ">=18" },
    optionalDependencies: Object.fromEntries(Object.keys(PLATFORMS).map((p) => [packageName(p), version])),
  });
  writeFileSync(join(root, "README.md"), "# scrybe-cli\n\nCode memory for AI agents: indexes repositories into a local vector store and answers semantic searches over the command line and MCP.\n\nhttps://github.com/siaarzh/scrybe\n");
  written.push("scrybe-cli");
  return written;
}

if (import.meta.url === `file://${process.argv[1]}` || process.argv[1]?.endsWith("assemble.mjs")) {
  const args = process.argv.slice(2);
  const opt = (name) => {
    const i = args.indexOf(name);
    if (i < 0) return undefined;
    const v = args[i + 1];
    args.splice(i, 2);
    return v;
  };
  const version = opt("--version");
  const out = opt("--out");
  const license = opt("--license");
  if (!version || !out || args.length === 0) {
    console.error("usage: node assemble.mjs --version <v> --out <dir> [--license <file>] <platform>=<folder> ...");
    process.exit(2);
  }
  const builds = Object.fromEntries(args.map((a) => {
    const i = a.indexOf("=");
    return [a.slice(0, i), a.slice(i + 1)];
  }));
  for (const name of assemble({ version, out, license, builds })) console.log(join(out, name));
}
