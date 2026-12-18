// Writes THIRD-PARTY-NOTICES.txt for the scrybe-rs and scrybe-relay binaries built for one target: every crate they
// link (normal dependencies only, no dev or build ones), with its licence files copied from the crate's source folder.
// A crate that ships no licence file gets the standard text of its licence once at the end; texts are kept for MIT
// and Apache-2.0 only, and any other licence without a file is listed by name with its SPDX link and a warning.
// Usage: node notices.mjs --target <triple> --out <file> [--manifest-path <Cargo.toml>] [--features <list>]
//        [--onnxruntime <folder of an unpacked onnxruntime release>]
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOTS = ["scrybe-rs", "scrybe-relay"];
const LICENCE_FILE = /^(licen[cs]e|copying|notice)/i;
const STANDARD_TEXTS = { MIT: "MIT.txt", "Apache-2.0": "Apache-2.0.txt" };
const RULE = "=".repeat(80);

/** The SPDX ids an expression names, old `MIT/Apache-2.0` style included. */
export function licenceIds(expression) {
  return [...new Set((expression ?? "").split(/[\s()/]+/).filter((t) => t && !["OR", "AND", "WITH"].includes(t)))];
}

/** Licence files in a crate folder, and inside a top-level LICENSES folder. */
export function licenceFiles(dir) {
  const out = [];
  for (const name of readdirSync(dir).sort()) {
    if (!LICENCE_FILE.test(name)) continue;
    const path = join(dir, name);
    const st = statSync(path);
    if (st.isFile()) out.push(path);
    else if (st.isDirectory()) for (const inner of readdirSync(path).sort()) if (statSync(join(path, inner)).isFile()) out.push(join(path, inner));
  }
  return out;
}

/** The packages the root binaries link, by walking normal dependency edges from them. */
export function linkedPackages(meta, roots = ROOTS) {
  const byId = new Map(meta.packages.map((p) => [p.id, p]));
  const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n]));
  const start = meta.workspace_members.filter((id) => roots.includes(byId.get(id)?.name));
  if (start.length !== roots.length) throw new Error(`expected workspace members ${roots.join(", ")}`);
  const seen = new Set();
  const todo = [...start];
  while (todo.length) {
    const id = todo.pop();
    if (seen.has(id)) continue;
    seen.add(id);
    for (const d of nodes.get(id)?.deps ?? []) if (d.dep_kinds.some((k) => k.kind === null)) todo.push(d.pkg);
  }
  return [...seen].filter((id) => !start.includes(id)).map((id) => byId.get(id)).sort((a, b) => a.name.localeCompare(b.name) || a.version.localeCompare(b.version));
}

export function render(packages, { onnxruntime, warn = () => {} } = {}) {
  const parts = [`Third-party software in this package\n${RULE}\n\nThe scrybe binaries include the following open-source components. Each is listed with its licence and the licence files its authors ship.\n`];
  const needText = new Set();
  // Identical licence texts are printed once and referred to after that.
  const printed = new Map();
  for (const p of packages) {
    const dir = dirname(p.manifest_path);
    const files = licenceFiles(dir);
    if (p.license_file && existsSync(join(dir, p.license_file)) && !files.includes(join(dir, p.license_file))) files.push(join(dir, p.license_file));
    const head = [`${RULE}\n${p.name} ${p.version}`, `Licence: ${p.license ?? "(not stated)"}`];
    if (p.repository) head.push(`Repository: ${p.repository}`);
    if (p.authors?.length) head.push(`Authors: ${p.authors.join(", ")}`);
    parts.push(head.join("\n") + "\n");
    if (files.length) {
      for (const f of files) {
        const name = f.slice(dir.length + 1);
        const text = readFileSync(f, "utf8").trimEnd();
        const first = printed.get(text);
        if (first) parts.push(`--- ${name}: word for word the same as ${first} above ---\n`);
        else {
          printed.set(text, `${p.name} ${p.version} ${name}`);
          parts.push(`--- ${name} ---\n${text}\n`);
        }
      }
    } else {
      const ids = licenceIds(p.license);
      for (const id of ids) needText.add(id);
      parts.push(`(This crate ships no licence file; the standard text of ${ids.join(", ") || "its licence"} is at the end of this file.)\n`);
    }
  }
  if (onnxruntime) {
    for (const name of ["LICENSE", "ThirdPartyNotices.txt"]) {
      const f = join(onnxruntime, name);
      if (!existsSync(f)) throw new Error(`${f} is missing`);
      parts.push(`${RULE}\nONNX Runtime (Microsoft): ${name}\n\n${readFileSync(f, "utf8").trimEnd()}\n`);
    }
  }
  if (needText.size) {
    parts.push(`${RULE}\nSTANDARD LICENCE TEXTS\n`);
    for (const id of [...needText].sort()) {
      if (STANDARD_TEXTS[id]) parts.push(`${RULE}\n${id}\n\n${readFileSync(join(HERE, "licenses", STANDARD_TEXTS[id]), "utf8").trimEnd()}\n`);
      else {
        warn(`no standard text kept for ${id}: listed by name only`);
        parts.push(`${RULE}\n${id}\n\nhttps://spdx.org/licenses/${id}.html\n`);
      }
    }
  }
  return parts.join("\n");
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const args = process.argv.slice(2);
  const opt = (name) => {
    const i = args.indexOf(name);
    return i < 0 ? undefined : args[i + 1];
  };
  const target = opt("--target");
  const out = opt("--out");
  if (!target || !out) {
    console.error("usage: node notices.mjs --target <triple> --out <file> [--manifest-path <Cargo.toml>] [--features <list>] [--onnxruntime <folder>]");
    process.exit(2);
  }
  const cargoArgs = ["metadata", "--format-version", "1", "--locked", "--filter-platform", target, "--manifest-path", opt("--manifest-path") ?? join(HERE, "..", "Cargo.toml")];
  if (opt("--features")) cargoArgs.push("--features", opt("--features"));
  const meta = JSON.parse(execFileSync("cargo", cargoArgs, { encoding: "utf8", maxBuffer: 256 << 20, windowsHide: true }));
  const packages = linkedPackages(meta);
  writeFileSync(out, render(packages, { onnxruntime: opt("--onnxruntime"), warn: (m) => console.error(`notices: ${m}`) }));
  console.log(`${out}: ${packages.length} crates for ${target}`);
}
