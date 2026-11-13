import * as lancedb from "@lancedb/lancedb";
import { Schema, Field, Utf8, Int32, Float32, FixedSizeList } from "apache-arrow";
import { mkdirSync, statSync, readdirSync, existsSync, rmSync, readFileSync, writeFileSync } from "fs";
import { join } from "path";
import { config } from "./config.js";
import type { CodeChunk, SearchResult, KnowledgeChunk, KnowledgeSearchResult } from "./types.js";
import type { HealthResult } from "./health-probe.js";

const DB_PATH = join(config.dataDir, "lancedb");

// ─── Per-table sidecar ────────────────────────────────────────────────────────

/** Current chunk-ID scheme written to new tables. Scheme 2 = item_path + item_url + item_type + normalizeContent in hash. */
export const CURRENT_CHUNK_ID_SCHEME = 2;
export const CURRENT_CHUNK_ID_SCHEME_VERSION = "0.31.0";

/**
 * Current knowledge (ticket) table schema version.
 * Version 2 = Plan 42 metadata columns added (state, labels, assignees, milestone, confidential).
 * Tables created before v0.41.0 will be missing these columns and need drop-recreate + reindex.
 */
export const CURRENT_KNOWLEDGE_SCHEMA_VERSION = 2;
export const CURRENT_KNOWLEDGE_SCHEMA_VERSION_INTRODUCED_IN = "0.41.0";

/**
 * Per-table sidecar shape. Plan 47 fields are required; all other plans add
 * optional fields additively. The index signature lets callers merge arbitrary
 * fields without casting.
 */
export interface TableMeta {
  chunk_id_scheme: number | string;
  chunk_id_scheme_introduced_in?: string;
  [key: string]: unknown;
}

function tableMetaPath(tableName: string): string {
  return join(DB_PATH, `${tableName}-meta.json`);
}

export function readTableMeta(tableName: string): TableMeta | null {
  const p = tableMetaPath(tableName);
  if (!existsSync(p)) return null;
  try {
    return JSON.parse(readFileSync(p, "utf8")) as TableMeta;
  } catch {
    return null;
  }
}

/**
 * Read-modify-write the per-table sidecar.
 * Reads any existing fields, merges `fields` on top (supplied values win on
 * collision), and writes back. Guarantees that Plan-47 chunk-id-scheme fields
 * survive when Plan-23 model fields are added, and vice versa.
 */
export function writeTableMeta(tableName: string, fields: Partial<TableMeta>): void {
  mkdirSync(DB_PATH, { recursive: true });
  const existing = readTableMeta(tableName) ?? {} as TableMeta;
  const merged: TableMeta = { ...existing, ...fields } as TableMeta;
  writeFileSync(tableMetaPath(tableName), JSON.stringify(merged, null, 2) + "\n", "utf8");
}

export function needsMigration(tableName: string): boolean {
  const meta = readTableMeta(tableName);
  if (!meta) return true; // missing sidecar = old-scheme table
  const scheme = meta.chunk_id_scheme;
  if (typeof scheme === "string") return true; // in-progress marker
  return scheme < CURRENT_CHUNK_ID_SCHEME;
}

/**
 * Returns true when the sidecar indicates the knowledge table already has the
 * Plan-42 metadata columns (state, labels, assignees, milestone, confidential).
 * Detection is sidecar-first (fast, no DB open); schema-shape is used only as
 * fallback when the sidecar lacks the field (e.g. table predates v0.41.0).
 */
/**
 * Whether a knowledge table is already at the current metadata-schema version.
 * Reads the `knowledge_schema_version` field from the table's sidecar — it does
 * NOT inspect the Arrow columns. Absent/older sidecar = needs the backfill migration.
 * (Fresh tables stamp the version at creation; see getProjectTable.)
 */
export function knowledgeTableMetadataUpToDate(tableName: string): boolean {
  const meta = readTableMeta(tableName);
  if (meta === null) return false; // no sidecar = pre-v0.41.0 table
  const v = meta["knowledge_schema_version"];
  if (typeof v === "number") return v >= CURRENT_KNOWLEDGE_SCHEMA_VERSION;
  return false; // absent = pre-v0.41.0
}

export function makeSchema(dimensions: number): Schema {
  return new Schema([
    new Field("chunk_id", new Utf8(), false),
    new Field("project_id", new Utf8(), false),
    new Field("item_path", new Utf8(), false),
    new Field("content", new Utf8(), false),
    new Field("start_line", new Int32(), false),
    new Field("end_line", new Int32(), false),
    new Field("language", new Utf8(), false),
    new Field("symbol_name", new Utf8(), false),
    new Field(
      "vector",
      new FixedSizeList(dimensions, new Field("item", new Float32(), false)),
      false
    ),
  ]);
}

export function makeKnowledgeSchema(dimensions: number): Schema {
  return new Schema([
    new Field("chunk_id", new Utf8(), false),
    new Field("project_id", new Utf8(), false),
    new Field("source_id", new Utf8(), false),
    new Field("item_path", new Utf8(), false),
    new Field("item_url", new Utf8(), false),
    new Field("item_type", new Utf8(), false),
    new Field("author", new Utf8(), false),
    new Field("timestamp", new Utf8(), false),
    new Field("content", new Utf8(), false),
    // ─── Ticket metadata columns (Plan 42) ────────────────────────────────────
    new Field("state", new Utf8(), false),
    new Field("labels", new Utf8(), false),
    new Field("assignees", new Utf8(), false),
    new Field("milestone", new Utf8(), false),
    new Field("confidential", new Utf8(), false),
    new Field(
      "vector",
      new FixedSizeList(dimensions, new Field("item", new Float32(), false)),
      false
    ),
  ]);
}

let _db: lancedb.Connection | null = null;
const _tableCache = new Map<string, lancedb.Table>();

// ─── Health cache ─────────────────────────────────────────────────────────────

const HEALTH_TTL_MS = (() => {
  const raw = parseInt(process.env["SCRYBE_HEALTH_TTL_MS"] ?? "", 10);
  return Number.isFinite(raw) && raw > 0 ? raw : 60_000;
})();

const _healthCache = new Map<string, HealthResult>();

/** Invalidate the health cache for a table (call after writes that could affect health). */
export function invalidateHealthCache(tableName: string): void {
  _healthCache.delete(tableName);
}

// ─── Vector (ANN) index presence cache ────────────────────────────────────────
//
// Mirrors the FTS index-presence check below, but cached: search-mode selection
// runs on every query, so a listIndices()+countRows() round trip per search would
// be wasteful. The cache holds a plain boolean per table; callers that build or
// drop a vector index MUST invalidate it (createVectorIndex does so itself).

const _vectorIndexCache = new Map<string, boolean>();

/**
 * Invalidate the cached vector-index-presence flag for a table.
 * Call after building, dropping, or recreating a table's vector index so the
 * next search recomputes presence instead of trusting a stale cached value.
 */
export function invalidateVectorIndexCache(tableName: string): void {
  _vectorIndexCache.delete(tableName);
}

/**
 * Whether `tableName` has a live hnswSq (or other ANN) index on the `vector`
 * column. Result is cached per table name until invalidated — see
 * invalidateVectorIndexCache. Same manifest+on-disk-UUID-dir verification
 * pattern as ftsIndexExists (a manifest entry can outlive its UUID dir after
 * a version prune).
 */
async function vectorIndexPresent(tableName: string, table: lancedb.Table): Promise<boolean> {
  const cached = _vectorIndexCache.get(tableName);
  if (cached !== undefined) return cached;
  const indices = await table.listIndices();
  const inManifest = indices.some(
    (idx) => idx.indexType.toUpperCase().includes("HNSW") && idx.columns.includes("vector"),
  );
  let exists = false;
  if (inManifest) {
    const indicesDir = join(DB_PATH, `${tableName}.lance`, "_indices");
    exists =
      existsSync(indicesDir) &&
      readdirSync(indicesDir, { withFileTypes: true }).some((e) => e.isDirectory());
  }
  _vectorIndexCache.set(tableName, exists);
  return exists;
}

/**
 * Apply the search-mode decision to a vector query: exact/flat when the ANN
 * index feature is disabled (SCRYBE_VECTOR_INDEX=false — the force-exact
 * escape) or when no vector index exists yet on this table; approximate
 * (index + refineFactor) when a vector index is present and enabled.
 *
 * Calling bypassVectorIndex() is safe even when no index exists at all (LanceDB
 * just brute-forces either way) — this keeps the "exact" path explicit rather
 * than relying on absence-of-index as an implicit fallback.
 */
async function applySearchMode(
  query: lancedb.VectorQuery,
  tableName: string,
  table: lancedb.Table,
  topK: number,
): Promise<lancedb.VectorQuery> {
  if (!config.vectorIndexEnabled) return query.bypassVectorIndex();
  const hasIndex = await vectorIndexPresent(tableName, table);
  if (!hasIndex) return query.bypassVectorIndex();
  // refineFactor sizes the exact-rescore window; ef sizes the HNSW traversal
  // beam (the actual recall lever). LanceDB hard-requires ef >= topK*refineFactor,
  // so floor it there; config.vectorEf lifts it above that floor for tail recall.
  const refineFactor = config.vectorRefineFactor;
  const ef = Math.max(config.vectorEf, topK * refineFactor);
  return query.refineFactor(refineFactor).ef(ef);
}

/**
 * Get or compute the health of a LanceDB table.
 * Uses an in-memory cache with a 60s TTL (env: SCRYBE_HEALTH_TTL_MS).
 * Pass `force: true` to bypass the cache for this call.
 */
export async function getTableHealth(
  tableName: string,
  opts: { force?: boolean; expectedDimensions?: number } = {}
): Promise<HealthResult> {
  if (!opts.force) {
    const cached = _healthCache.get(tableName);
    if (cached && Date.now() - cached.checked_at < HEALTH_TTL_MS) {
      return cached;
    }
  }
  const { probeTableHealth } = await import("./health-probe.js");
  const result = await probeTableHealth(tableName, { expectedDimensions: opts.expectedDimensions });
  // Only cache definitive results (not "unknown" — those are transient)
  if (result.state !== "unknown") {
    _healthCache.set(tableName, result);
  }
  return result;
}

function isCommitConflict(err: unknown): boolean {
  const msg = err instanceof Error ? err.message : String(err);
  return /commit conflict|cannot be automatically resolved/i.test(msg);
}

function evictTableCache(tableName: string): void {
  _tableCache.delete(tableName);
}

async function writeWithRetry<T>(
  tableName: string,
  op: (t: lancedb.Table) => Promise<T>
): Promise<T> {
  const table = await openExistingTable(tableName);
  if (!table) throw new Error(`Table '${tableName}' not found`);
  try {
    return await op(table);
  } catch (err) {
    if (!isCommitConflict(err)) throw err;
    // Stale handle — evict, reopen, single retry
    evictTableCache(tableName);
    const fresh = await openExistingTable(tableName);
    if (!fresh) throw err;
    process.stderr.write(`[scrybe] commit conflict on '${tableName}' — evicting cached table handle and retrying\n`);
    return await op(fresh);
  }
}

async function getDb(): Promise<lancedb.Connection> {
  if (!_db) {
    mkdirSync(DB_PATH, { recursive: true });
    _db = await lancedb.connect(DB_PATH);
  }
  return _db;
}

async function getProjectTable(
  tableName: string,
  dimensions: number,
  profile: "code" | "knowledge"
): Promise<lancedb.Table> {
  const cached = _tableCache.get(tableName);
  if (cached) return cached;
  const db = await getDb();
  const names = await db.tableNames();
  let table: lancedb.Table;
  if (names.includes(tableName)) {
    table = await db.openTable(tableName);
  } else {
    const schema =
      profile === "code"
        ? makeSchema(dimensions)
        : makeKnowledgeSchema(dimensions);
    table = await db.createEmptyTable(tableName, schema);
    // Stamp scheme 2 on new tables — they were created with the new hash contract.
    // Knowledge tables also stamp the metadata-schema version so a freshly-created
    // table isn't false-positive flagged for the Plan 42 backfill migration (which
    // treats an absent knowledge_schema_version as a pre-v0.41.0 table to drop-recreate).
    const meta: Partial<TableMeta> = {
      chunk_id_scheme: CURRENT_CHUNK_ID_SCHEME,
      chunk_id_scheme_introduced_in: CURRENT_CHUNK_ID_SCHEME_VERSION,
    };
    if (profile === "knowledge") {
      meta.knowledge_schema_version = CURRENT_KNOWLEDGE_SCHEMA_VERSION;
      meta.knowledge_schema_version_introduced_in = CURRENT_KNOWLEDGE_SCHEMA_VERSION_INTRODUCED_IN;
    }
    writeTableMeta(tableName, meta);
  }
  _tableCache.set(tableName, table);
  return table;
}

export function escapeSql(value: string): string {
  return value.replace(/'/g, "''");
}

export async function openExistingTable(tableName: string): Promise<lancedb.Table | null> {
  const cached = _tableCache.get(tableName);
  if (cached) return cached;
  const db = await getDb();
  const names = await db.tableNames();
  if (!names.includes(tableName)) return null;
  const table = await db.openTable(tableName);
  _tableCache.set(tableName, table);
  return table;
}

// ─── Code table operations ────────────────────────────────────────────────────

export async function upsert(
  chunks: CodeChunk[],
  vectors: number[][],
  tableName: string,
  dimensions: number
): Promise<void> {
  if (chunks.length === 0) return;
  const table = await getProjectTable(tableName, dimensions, "code");
  const schema = await table.schema();
  const rows = chunks.map((chunk, i) => ({
    chunk_id: chunk.chunk_id,
    project_id: chunk.project_id,
    item_path: chunk.item_path,
    content: chunk.content,
    start_line: chunk.start_line,
    end_line: chunk.end_line,
    language: chunk.language,
    symbol_name: chunk.symbol_name,
    vector: Array.from(vectors[i]),
  }));
  // Build a schema-typed Arrow Table so that mergeInsert.execute() gets correct
  // column types (non-nullable fields, int32 for line numbers, FixedSizeList for vector).
  // mergeInsert.execute() calls fromDataToBuffer without schema, which infers nullable=true
  // and double for integers — passing an ArrowTable with the table schema avoids the mismatch.
  const arrowTable = lancedb.makeArrowTable(rows, { schema });
  await table.mergeInsert(["chunk_id"])
    .whenMatchedUpdateAll()
    .whenNotMatchedInsertAll()
    .execute(arrowTable);
  // maybeCompact removed — end-of-run compactTableWithGrace handles housekeeping.
}

export async function search(
  queryVector: number[],
  projectId: string,
  topK: number,
  tableName: string,
  dimensions: number,
  chunkIdIn?: string[]
): Promise<SearchResult[]> {
  const table = await getProjectTable(tableName, dimensions, "code");
  let where = `project_id = '${escapeSql(projectId)}'`;
  if (chunkIdIn && chunkIdIn.length > 0) {
    const ids = chunkIdIn.map((id) => `'${escapeSql(id)}'`).join(", ");
    where += ` AND chunk_id IN (${ids})`;
  }
  let query = (table.search(Float32Array.from(queryVector)) as lancedb.VectorQuery)
    .distanceType("cosine")
    .where(where)
    .limit(topK);
  query = await applySearchMode(query, tableName, table, topK);
  const rows = await query.toArray();

  return rows.map((row) => ({
    chunk_id: String(row.chunk_id),
    score: 1 - Number(row._distance ?? 0),
    project_id: String(row.project_id),
    source_id: "",   // threaded in by search.ts fan-out
    item_path: String(row.item_path),
    start_line: Number(row.start_line),
    end_line: Number(row.end_line),
    language: String(row.language),
    symbol_name: String(row.symbol_name),
    content: String(row.content),
    branches: [] as string[],  // annotated by search.ts after rerank
  }));
}

export async function ftsSearch(
  query: string,
  projectId: string,
  topK: number,
  tableName: string,
  chunkIdIn?: string[]
): Promise<SearchResult[]> {
  const table = await openExistingTable(tableName);
  if (!table) return [];
  let where = `project_id = '${escapeSql(projectId)}'`;
  if (chunkIdIn && chunkIdIn.length > 0) {
    const ids = chunkIdIn.map((id) => `'${escapeSql(id)}'`).join(", ");
    where += ` AND chunk_id IN (${ids})`;
  }
  const rows = await (table.search(query, "fts", "content") as lancedb.Query)
    .where(where)
    .limit(topK)
    .toArray();
  return rows.map((row) => ({
    chunk_id: String(row.chunk_id),
    score: 0,
    project_id: String(row.project_id),
    source_id: "",   // threaded in by search.ts fan-out
    item_path: String(row.item_path),
    start_line: Number(row.start_line),
    end_line: Number(row.end_line),
    language: String(row.language),
    symbol_name: String(row.symbol_name),
    content: String(row.content),
    branches: [] as string[],  // annotated by search.ts after rerank
  }));
}

async function ftsIndexExists(table: lancedb.Table, tableName: string, column: string): Promise<boolean> {
  const indices = await table.listIndices();
  const inManifest = indices.some(
    (idx) => idx.indexType.toUpperCase().includes("FTS") && idx.columns.includes(column),
  );
  if (!inManifest) return false;
  // Verify the UUID dirs actually exist — manifest can reference a UUID that was deleted.
  const indicesDir = join(DB_PATH, `${tableName}.lance`, "_indices");
  if (!existsSync(indicesDir)) return false;
  return readdirSync(indicesDir, { withFileTypes: true }).some((e) => e.isDirectory());
}

export async function createFtsIndex(tableName: string): Promise<void> {
  const table = await openExistingTable(tableName);
  if (!table) return;
  if ((await table.countRows()) === 0) return;
  if (await ftsIndexExists(table, tableName, "content")) return;
  await writeWithRetry(tableName, async (t) => {
    await t.createIndex("content", {
      config: lancedb.Index.fts({ stem: false, lowercase: true }),
      replace: true,
    });
    await maybeCompact(t);
  });
}

/**
 * Build a native LanceDB `hnswSq` (HNSW + int8 scalar quantization) index on the
 * `vector` column, gated on a row-count threshold (SCRYBE_VECTOR_INDEX_MIN_ROWS,
 * default 10,000 — small tables stay flat/exact). Skips if a vector index is
 * already present, unless `opts.force` is set (Plan 95 Phase 4 — rebuild
 * cadence), in which case the index is rebuilt in place via `replace: true`
 * (drop + recreate the index only — vectors are never re-embedded, and rows
 * are never rewritten). MUST be built with `distanceType: "cosine"` — an
 * L2-metric index is silently ignored by scrybe's cosine queries (LanceDB
 * warns and falls back to brute-force instead of erroring).
 *
 * Callers: `src/daemon/vector-index-backfill.ts` invokes this directly — the
 * plain (additive) path for the Phase 3 idle backfill, and the `force: true`
 * path for the Phase 4 rebuild cadence (both funnel through the same
 * one-at-a-time idle-gated queue there, so two builds for the same table
 * never run concurrently).
 */
export async function createVectorIndex(
  tableName: string,
  opts: { force?: boolean } = {}
): Promise<void> {
  const table = await openExistingTable(tableName);
  if (!table) return;
  if ((await table.countRows()) < config.vectorIndexMinRows) return;
  if (!opts.force && (await vectorIndexPresent(tableName, table))) return;
  await writeWithRetry(tableName, async (t) => {
    await t.createIndex("vector", {
      // numPartitions:1 = a single HNSW graph, no IVF partition layer to
      // under-probe (nprobes can't miss a partition that doesn't exist). This
      // is LanceDB's documented recommendation for HNSW and is the empirical
      // default at current table sizes; pinning it guards against the default
      // formula changing at other row counts / LanceDB versions (see ADR-0010).
      config: lancedb.Index.hnswSq({ distanceType: "cosine", numPartitions: 1 }),
      replace: true,
    });
    await maybeCompact(t);
  });
  invalidateVectorIndexCache(tableName);
  // Evict the cached search handle too: a replace:true (re)build turns over the
  // index UUID dir, and the recurring rebuild cadence makes this churn ongoing.
  // A stale pre-rebuild handle can error once the compaction grace prunes the old
  // dir (see memory architecture-mcp-table-handle-staleness). Cheap insurance.
  evictTableCache(tableName);
}

export async function deleteProject(projectId: string, tableName: string): Promise<void> {
  const existing = await openExistingTable(tableName);
  if (!existing) return;
  await writeWithRetry(tableName, async (t) => {
    await t.delete(`project_id = '${escapeSql(projectId)}'`);
    await maybeCompact(t);
  });
}

const DELETE_BATCH = 1000;

/**
 * Delete a project's rows except those whose chunk_id is in `keep`, in batched
 * `IN (...)` deletes. With nothing to keep it is the single project-wide delete.
 * Returns the number of distinct chunk ids deleted.
 */
export async function deleteProjectExcept(
  projectId: string,
  tableName: string,
  keep: ReadonlySet<string>
): Promise<number> {
  if (keep.size === 0) {
    const before = await countTableRows(tableName);
    await deleteProject(projectId, tableName);
    return before;
  }
  const existing = await openExistingTable(tableName);
  if (!existing) return 0;
  const doomed = [...new Set(await listChunkIds(projectId, tableName))].filter((id) => !keep.has(id));
  if (doomed.length === 0) return 0;
  const projectFilter = `project_id = '${escapeSql(projectId)}'`;
  await writeWithRetry(tableName, async (t) => {
    for (let i = 0; i < doomed.length; i += DELETE_BATCH) {
      const ids = doomed.slice(i, i + DELETE_BATCH).map((id) => `'${escapeSql(id)}'`).join(", ");
      await t.delete(`${projectFilter} AND chunk_id IN (${ids})`);
    }
    await maybeCompact(t);
  });
  return doomed.length;
}

export async function deleteFileChunks(
  projectId: string,
  filePath: string,
  tableName: string
): Promise<void> {
  const existing = await openExistingTable(tableName);
  if (!existing) return;
  await writeWithRetry(tableName, async (t) => {
    await t.delete(
      `project_id = '${escapeSql(projectId)}' AND item_path = '${escapeSql(filePath)}'`
    );
    await maybeCompact(t);
  });
}

// ─── Knowledge table operations ───────────────────────────────────────────────

export async function upsertKnowledge(
  chunks: KnowledgeChunk[],
  vectors: number[][],
  tableName: string,
  dimensions: number
): Promise<void> {
  if (chunks.length === 0) return;
  const table = await getProjectTable(tableName, dimensions, "knowledge");
  const schema = await table.schema();
  const rows = chunks.map((chunk, i) => ({
    chunk_id: chunk.chunk_id,
    project_id: chunk.project_id,
    source_id: chunk.source_id,
    item_path: chunk.item_path,
    item_url: chunk.item_url,
    item_type: chunk.item_type,
    author: chunk.author,
    timestamp: chunk.timestamp,
    content: chunk.content,
    // ─── Ticket metadata (Plan 42) — default '' for non-ticket chunks ─────────
    state: chunk.state ?? "",
    labels: chunk.labels ?? "",
    assignees: chunk.assignees ?? "",
    milestone: chunk.milestone ?? "",
    confidential: chunk.confidential ?? "",
    vector: Array.from(vectors[i]),
  }));
  // Same schema-typing approach as upsert() — see comment there.
  const arrowTable = lancedb.makeArrowTable(rows, { schema });
  await table.mergeInsert(["chunk_id"])
    .whenMatchedUpdateAll()
    .whenNotMatchedInsertAll()
    .execute(arrowTable);
  // maybeCompact removed — end-of-run compactTableWithGrace handles housekeeping.
}

export async function searchKnowledge(
  queryVector: number[],
  projectId: string,
  topK: number,
  tableName: string,
  dimensions: number
): Promise<KnowledgeSearchResult[]> {
  const table = await getProjectTable(tableName, dimensions, "knowledge");
  let query = (table.search(Float32Array.from(queryVector)) as lancedb.VectorQuery)
    .distanceType("cosine")
    .where(`project_id = '${escapeSql(projectId)}'`)
    .limit(topK);
  query = await applySearchMode(query, tableName, table, topK);
  const rows = await query.toArray();

  return rows.map((row) => ({
    score: 1 - Number(row._distance ?? 0),
    project_id: String(row.project_id),
    source_id: String(row.source_id ?? ""),
    item_path: String(row.item_path),
    item_url: String(row.item_url),
    item_type: String(row.item_type),
    author: String(row.author),
    timestamp: String(row.timestamp),
    content: String(row.content),
    // ─── Ticket metadata (Plan 42) ─────────────────────────────────────────────
    state: String(row.state ?? ""),
    labels: String(row.labels ?? ""),
    assignees: String(row.assignees ?? ""),
    milestone: String(row.milestone ?? ""),
    confidential: String(row.confidential ?? ""),
  }));
}

export async function ftsSearchKnowledge(
  query: string,
  projectId: string,
  topK: number,
  tableName: string
): Promise<KnowledgeSearchResult[]> {
  const table = await openExistingTable(tableName);
  if (!table) return [];
  const rows = await (table.search(query, "fts", "content") as lancedb.Query)
    .where(`project_id = '${escapeSql(projectId)}'`)
    .limit(topK)
    .toArray();
  return rows.map((row) => ({
    score: 0,
    project_id: String(row.project_id),
    source_id: String(row.source_id ?? ""),
    item_path: String(row.item_path),
    item_url: String(row.item_url),
    item_type: String(row.item_type),
    author: String(row.author),
    timestamp: String(row.timestamp),
    content: String(row.content),
    // ─── Ticket metadata (Plan 42) ─────────────────────────────────────────────
    state: String(row.state ?? ""),
    labels: String(row.labels ?? ""),
    assignees: String(row.assignees ?? ""),
    milestone: String(row.milestone ?? ""),
    confidential: String(row.confidential ?? ""),
  }));
}

export async function createKnowledgeFtsIndex(tableName: string): Promise<void> {
  const table = await openExistingTable(tableName);
  if (!table) return;
  if ((await table.countRows()) === 0) return;
  if (await ftsIndexExists(table, tableName, "content")) return;
  await writeWithRetry(tableName, async (t) => {
    await t.createIndex("content", {
      config: lancedb.Index.fts({ stem: false, lowercase: true }),
      replace: true,
    });
    await maybeCompact(t);
  });
}

export async function deleteKnowledgeProject(projectId: string, tableName: string): Promise<void> {
  const existing = await openExistingTable(tableName);
  if (!existing) return;
  await writeWithRetry(tableName, async (t) => {
    await t.delete(`project_id = '${escapeSql(projectId)}'`);
    await maybeCompact(t);
  });
}

export async function deleteKnowledgeSource(
  projectId: string,
  itemPath: string,
  tableName: string
): Promise<void> {
  const existing = await openExistingTable(tableName);
  if (!existing) return;
  await writeWithRetry(tableName, async (t) => {
    await t.delete(
      `project_id = '${escapeSql(projectId)}' AND item_path = '${escapeSql(itemPath)}'`
    );
    await maybeCompact(t);
  });
}

// ─── Compaction ───────────────────────────────────────────────────────────────

export const COMPACT_THRESHOLD = parseInt(process.env.SCRYBE_LANCE_COMPACT_THRESHOLD ?? "10", 10);

// Grace window for `optimize({ cleanupOlderThan })`. Long enough for a typical
// search+rerank to complete, short enough that a multi-batch indexing burst
// can't accumulate gigabytes of orphaned fragments before pruning runs.
// Tunable via SCRYBE_LANCE_GRACE_MS.
const DEFAULT_GRACE_MS = 60_000;
const GRACE_MS = (() => {
  const raw = parseInt(process.env.SCRYBE_LANCE_GRACE_MS ?? "", 10);
  return Number.isFinite(raw) && raw >= 0 ? raw : DEFAULT_GRACE_MS;
})();

function dirBytes(dir: string): number {
  if (!existsSync(dir)) return 0;
  let total = 0;
  const walk = (d: string): void => {
    for (const entry of readdirSync(d, { withFileTypes: true })) {
      const full = join(d, entry.name);
      if (entry.isDirectory()) walk(full);
      else { try { total += statSync(full).size; } catch { /* ignore races */ } }
    }
  };
  walk(dir);
  return total;
}

function dirSizeBytes(tableName: string): number {
  return dirBytes(join(DB_PATH, `${tableName}.lance`));
}

/**
 * Compact a table when version count exceeds the threshold.
 * Keeps a brief grace window (default 60s) so an in-flight cross-process search
 * still sees its snapshot. The 1h grace used previously caused multi-GB bloat
 * during sustained indexing bursts.
 */
async function maybeCompact(table: lancedb.Table): Promise<void> {
  const versions = await table.listVersions();
  if (versions.length < COMPACT_THRESHOLD) return;
  await table.optimize({ cleanupOlderThan: new Date(Date.now() - GRACE_MS) });
}

/**
 * Result of a compaction call. The disk delta alone can't tell users whether
 * the bytes are real reclaim or pure manifest churn from the optimize() call
 * itself (which writes a new manifest version every time it runs and prunes
 * the prior one — ~400 B of noise per call). The compaction stats let callers
 * separate those signals.
 */
export interface CompactResult {
  /** max(0, dirSize before - dirSize after) — measured on disk. Includes manifest churn. */
  bytesFreed: number;
  /** True iff compaction merged or wrote fragments, or pruned >1 manifest version. */
  hadRealWork: boolean;
  /** Number of small fragments retired by compaction (CompactionStats.fragmentsRemoved). */
  fragmentsMerged: number;
  /** Number of manifest versions pruned. ≥1 every call (the optimize call self-prunes); >1 means real catch-up. */
  versionsPruned: number;
}

const EMPTY_COMPACT_RESULT: CompactResult = {
  bytesFreed: 0, hadRealWork: false, fragmentsMerged: 0, versionsPruned: 0,
};

/**
 * End-of-burst compaction — fires unconditionally (no version threshold) but
 * keeps the grace window. Called after each indexing run to clean up fragments
 * accumulated during the burst without disturbing concurrent readers.
 */
export async function compactTableWithGrace(tableName: string): Promise<CompactResult> {
  const table = await openExistingTable(tableName);
  if (!table) return EMPTY_COMPACT_RESULT;
  const before = dirSizeBytes(tableName);
  const stats = await table.optimize({ cleanupOlderThan: new Date(Date.now() - GRACE_MS) });
  const after = dirSizeBytes(tableName);
  return classify(before, after, stats);
}

/**
 * Full-purge compaction — removes all old versions with no grace period.
 * Called by `scrybe gc` where the user explicitly requested maximum reclaim.
 * Lance's `OptimizeStats.prune.bytesRemoved` is unreliable — it counts bytes
 * referenced by the dropped manifest version, not bytes physically deleted —
 * so the disk delta is measured directly. Compaction stats are returned so
 * callers can distinguish real reclaim from manifest-rewrite noise.
 */
export async function compactTable(tableName: string): Promise<CompactResult> {
  const table = await openExistingTable(tableName);
  if (!table) return EMPTY_COMPACT_RESULT;
  const before = dirSizeBytes(tableName);
  const stats = await table.optimize({ cleanupOlderThan: new Date() });
  const after = dirSizeBytes(tableName);
  return classify(before, after, stats);
}

function classify(
  before: number,
  after: number,
  stats: { compaction: { fragmentsRemoved: number; fragmentsAdded: number; filesRemoved: number; filesAdded: number }; prune: { oldVersionsRemoved: number } }
): CompactResult {
  const hadRealWork =
    stats.compaction.filesRemoved > 0 ||
    stats.compaction.filesAdded > 0 ||
    stats.prune.oldVersionsRemoved > 1;
  return {
    bytesFreed: Math.max(0, before - after),
    hadRealWork,
    fragmentsMerged: stats.compaction.fragmentsRemoved,
    versionsPruned: stats.prune.oldVersionsRemoved,
  };
}

/**
 * Return size (bytes) and version count for a table.
 * Size is computed by walking the .lance directory on disk.
 */
export async function getTableStats(tableName: string): Promise<{ sizeBytes: number; versionCount: number }> {
  const table = await openExistingTable(tableName);
  const versionCount = table ? (await table.listVersions()).length : 0;
  return { sizeBytes: dirSizeBytes(tableName), versionCount };
}

// ─── Table lifecycle ──────────────────────────────────────────────────────────

/**
 * Returns all chunk_ids for a project in a table.
 * Used by `scrybe gc` to find orphan chunks.
 */
export async function listChunkIds(projectId: string, tableName: string): Promise<string[]> {
  const table = await openExistingTable(tableName);
  if (!table) return [];
  const rows = await table
    .query()
    .select(["chunk_id"])
    .where(`project_id = '${escapeSql(projectId)}'`)
    .limit(Number.MAX_SAFE_INTEGER)
    .toArray();
  return rows.map((r) => String(r.chunk_id));
}

/**
 * Deletes specific chunks by chunk_id from a table.
 * Used by `scrybe gc` to remove orphan chunks.
 */
export async function deleteChunks(chunkIds: string[], tableName: string): Promise<void> {
  if (chunkIds.length === 0) return;
  const existing = await openExistingTable(tableName);
  if (!existing) return;
  const ids = chunkIds.map((id) => `'${escapeSql(id)}'`).join(", ");
  await writeWithRetry(tableName, async (t) => {
    await t.delete(`chunk_id IN (${ids})`);
    await maybeCompact(t);
  });
}

/** Count rows in a named table. Returns 0 if table doesn't exist. */
export async function countTableRows(tableName: string): Promise<number> {
  try {
    const table = await openExistingTable(tableName);
    if (!table) return 0;
    return await table.countRows();
  } catch {
    return 0;
  }
}

/** Drop a named table entirely (used by removeSource / removeProject). */
export async function dropTable(tableName: string): Promise<void> {
  const db = await getDb();
  const names = await db.tableNames();
  if (names.includes(tableName)) {
    await db.dropTable(tableName);
  }
  _tableCache.delete(tableName);
  _healthCache.delete(tableName);
  _vectorIndexCache.delete(tableName);
  // Clean up per-table sidecar
  const metaPath = tableMetaPath(tableName);
  if (existsSync(metaPath)) {
    try { rmSync(metaPath); } catch { /* non-fatal */ }
  }
}

/**
 * Drop a LanceDB table, recreate it with `newSchema`, and write `sidecarFields`
 * into the per-table sidecar via read-modify-write (existing sidecar fields survive).
 *
 * Shared by `scrybe migrate` (chunk-id rehash) and `scrybe model switch` (model swap).
 * The top-level command flows remain separate — only the table-recreation mechanics
 * are shared here.
 *
 * RISK: if the process crashes between drop and recreate, the table is gone.
 * The sidecar can be used to detect this state (missing table + valid sidecar).
 * Recovery: `scrybe index --full` on the affected source.
 */
export async function dropAndRecreateTable(
  tableName: string,
  newSchema: Schema,
  sidecarFields: Partial<TableMeta>,
): Promise<void> {
  const db = await getDb();
  const names = await db.tableNames();
  if (names.includes(tableName)) {
    await db.dropTable(tableName);
  }
  _tableCache.delete(tableName);
  _healthCache.delete(tableName);
  _vectorIndexCache.delete(tableName);
  await db.createEmptyTable(tableName, newSchema);
  writeTableMeta(tableName, sidecarFields);
}

/**
 * Delete `_indices/` UUID directories not referenced by any retained manifest version.
 * Lance's `optimize()` prunes manifest versions but leaves their UUID subdirs behind.
 *
 * Lance stores index UUIDs as raw 16-byte binary in Protobuf manifests (field tag 0x0a,
 * length 0x10). We scan every retained manifest for `\x0a\x10` + 16 bytes sequences and
 * convert to hyphenated UUID strings to match against `_indices/` subdirectory names.
 * We over-collect (any 0x0a10+16b match) — safe because false positives only mean we
 * retain extra dirs, never delete live ones.
 *
 * Returns zero on any filesystem error rather than risking wrong deletions.
 */
export async function pruneIndexOrphans(
  tableName: string,
): Promise<{ removed: number; bytesFreed: number }> {
  const tableDir = join(DB_PATH, `${tableName}.lance`);
  const indicesDir = join(tableDir, "_indices");
  const versionsDir = join(tableDir, "_versions");
  if (!existsSync(indicesDir) || !existsSync(versionsDir)) return { removed: 0, bytesFreed: 0 };

  // Collect UUIDs referenced by any retained manifest.
  const referenced = new Set<string>();
  for (const f of readdirSync(versionsDir)) {
    try {
      const buf = readFileSync(join(versionsDir, f));
      for (let i = 0; i < buf.length - 17; i++) {
        if (buf[i] === 0x0a && buf[i + 1] === 0x10) {
          const hex = buf.slice(i + 2, i + 18).toString("hex");
          referenced.add(
            `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`,
          );
        }
      }
    } catch { /* skip — better to keep orphans than delete live ones */ }
  }

  let removed = 0;
  let bytesFreed = 0;
  for (const entry of readdirSync(indicesDir, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    if (referenced.has(entry.name)) continue;
    const dir = join(indicesDir, entry.name);
    try {
      bytesFreed += dirBytes(dir);
      rmSync(dir, { recursive: true, force: true });
      removed++;
    } catch { /* concurrent writer — skip, next gc will catch it */ }
  }
  return { removed, bytesFreed };
}
