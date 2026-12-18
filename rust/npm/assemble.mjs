// Lays out the npm packages for the native build: a small `scrybe-cli` package whose `scrybe` command starts the
// right binary, and one package per platform holding that binary, which npm installs only on a matching system.
// Usage: node assemble.mjs --version <v> --out <dir> [--license <file>] [--expect <platform,...>] <platform>=<folder> ...
//   platform is one of linux-x64, linux-arm64, darwin-arm64, darwin-x64, win32-x64 (published as scrybe-cli-windows-x64); its folder holds the binaries and
//   THIRD-PARTY-NOTICES.txt. `scrybe-cli` lists only the platforms given; --expect refuses unless exactly those are
//   given. Writes <out>/<package>/ for each; run `npm pack` in each to get the tarballs. Nothing is published.
import { copyFileSync, mkdirSync, readdirSync, rmSync, statSync, writeFileSync, chmodSync } from "node:fs";
import { join } from "node:path";

export const PLATFORMS = {
  "linux-x64": { os: "linux", cpu: "x64", exe: "" },
  "linux-arm64": { os: "linux", cpu: "arm64", exe: "" },
  "darwin-arm64": { os: "darwin", cpu: "arm64", exe: "" },
  "darwin-x64": { os: "darwin", cpu: "x64", exe: "" },
  // npm refused the name scrybe-cli-win32-x64.
  "win32-x64": { os: "win32", cpu: "x64", exe: ".exe", npm: "windows-x64" },
};
export const packageName = (platform) => `scrybe-cli-${PLATFORMS[platform]?.npm ?? platform}`;
export const NOTICES = "THIRD-PARTY-NOTICES.txt";

const COMMON = {
  license: "MIT",
  repository: { type: "git", url: "https://github.com/siaarzh/scrybe.git" },
  homepage: "https://github.com/siaarzh/scrybe#readme",
};

// The launcher: finds the platform package npm installed and runs its binary with the same arguments.
const launcher = (platforms) => `#!/usr/bin/env node
"use strict";
const { spawnSync } = require("node:child_process");
const { dirname, join } = require("node:path");

const PACKAGES = ${JSON.stringify(Object.fromEntries(platforms.map((p) => [`${PLATFORMS[p].os} ${PLATFORMS[p].cpu}`, packageName(p)])), null, 2)};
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

export function assemble({ version, out, license, builds, expect }) {
  const given = Object.keys(builds);
  for (const platform of given) {
    if (!PLATFORMS[platform]) throw new Error(`unknown platform ${platform}; expected one of ${Object.keys(PLATFORMS).join(", ")}`);
  }
  if (given.length === 0) throw new Error("no platform builds given");
  if (expect) {
    const missing = expect.filter((p) => !given.includes(p));
    const extra = given.filter((p) => !expect.includes(p));
    if (missing.length || extra.length) throw new Error(`expected exactly ${expect.join(", ")}; missing: ${missing.join(", ") || "none"}; not expected: ${extra.join(", ") || "none"}`);
  }
  rmSync(out, { recursive: true, force: true });
  mkdirSync(out, { recursive: true });
  const written = [];
  for (const [platform, from] of Object.entries(builds)) {
    const p = PLATFORMS[platform];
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
  writeFileSync(join(root, "bin", "scrybe.js"), launcher(given));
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
    optionalDependencies: Object.fromEntries(given.map((p) => [packageName(p), version])),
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
  const expect = opt("--expect")?.split(",").map((p) => p.trim()).filter(Boolean);
  if (!version || !out || args.length === 0) {
    console.error("usage: node assemble.mjs --version <v> --out <dir> [--license <file>] [--expect <platform,...>] <platform>=<folder> ...");
    process.exit(2);
  }
  const builds = Object.fromEntries(args.map((a) => {
    const i = a.indexOf("=");
    return [a.slice(0, i), a.slice(i + 1)];
  }));
  try {
    for (const name of assemble({ version, out, license, builds, expect })) console.log(join(out, name));
  } catch (e) {
    console.error(`assemble: ${e.message}`);
    process.exit(1);
  }
}
