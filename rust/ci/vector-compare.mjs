// Compares the stored vectors each system wrote for the same folder, row by row on chunk_id.
// Usage: node vector-compare.mjs <dir with one <prefix><system> folder per system> [prefix, default vectors-]
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { createRequire } from "node:module";

const require = createRequire(join(process.cwd(), "node_modules", "x.js"));
const lancedb = require("@lancedb/lancedb");
const root = process.argv[2];
const prefix = process.argv[3] ?? "vectors-";

async function rows(dir) {
  const projects = JSON.parse(readFileSync(join(dir, "projects.json"), "utf8"));
  const table = projects.find((p) => p.id === "vec").sources[0].table_name;
  const db = await lancedb.connect(join(dir, "lancedb"));
  const t = await db.openTable(table);
  const out = new Map();
  for (const r of await t.query().select(["chunk_id", "vector"]).toArray()) out.set(r.chunk_id, Float32Array.from(r.vector));
  return out;
}

function compare(a, b) {
  let compared = 0, identical = 0, min = 1, sum = 0, onlyA = 0;
  for (const [k, va] of a) {
    const vb = b.get(k);
    if (!vb) { onlyA++; continue; }
    let d = 0, na = 0, nb = 0, same = va.length === vb.length;
    for (let i = 0; i < va.length; i++) { d += va[i] * vb[i]; na += va[i] ** 2; nb += vb[i] ** 2; if (va[i] !== vb[i]) same = false; }
    const cos = d / Math.sqrt(na * nb);
    compared++; sum += cos; min = Math.min(min, cos); if (same) identical++;
  }
  const onlyB = [...b.keys()].filter((k) => !a.has(k)).length;
  return { compared, identical, mean_cosine: compared ? +(sum / compared).toFixed(6) : null, min_cosine: compared ? +min.toFixed(6) : null, only_in_first: onlyA, only_in_second: onlyB };
}

const systems = readdirSync(root).filter((d) => d.startsWith(prefix)).sort();
const data = Object.fromEntries(await Promise.all(systems.map(async (s) => [s.slice(prefix.length), await rows(join(root, s))])));
const names = Object.keys(data);
console.log("rows per system:", Object.fromEntries(names.map((n) => [n, data[n].size])));
const cpu = (s) => { const f = join(root, prefix + s, "cpu.txt"); return existsSync(f) ? readFileSync(f, "utf8").trim() : "not recorded"; };
console.log("vector width per system:", Object.fromEntries(names.map((n) => [n, data[n].values().next().value?.length ?? 0])));
console.log("CPU per system:", Object.fromEntries(names.map((n) => [n, cpu(n)])));
let missing = 0;
for (let i = 0; i < names.length; i++) {
  for (let j = i + 1; j < names.length; j++) {
    const r = compare(data[names[i]], data[names[j]]);
    missing += r.only_in_first + r.only_in_second;
    console.log(`${names[i]} vs ${names[j]}: ${JSON.stringify(r)}`);
  }
}
// Different vectors are a measurement, not a failure; different chunks mean the systems indexed different text.
if (missing > 0) { console.error(`${missing} chunk(s) exist on one system only`); process.exit(1); }
