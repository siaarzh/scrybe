import { readFileSync, writeFileSync, mkdirSync, existsSync, renameSync, unlinkSync } from "fs";
import { join, dirname } from "path";
import { createHash } from "crypto";
import { config, readScrybeConfig, daemonEnvRefRemedy } from "./config.js";
import { dropTable } from "./vector-store.js";
import { wipeSource, getDB } from "./branch-state.js";
import { getPlugin } from "./plugins/index.js";
import { resolvePreset } from "./preset-resolver.js";
import type { Project, Source, EmbeddingConfig } from "./types.js";

const REGISTRY_PATH = join(config.dataDir, "projects.json");

// Raw shape as it may appear on disk (old flat model or new multi-source)
type RawProject = Project & {
  // Old flat-model fields (present during migration)
  root_path?: string;
  languages?: string[];
  source_config?: unknown;
  last_indexed?: string;
};

function load(): Project[] {
  return loadOrNull() ?? [];
}

/** The registry from one read of projects.json; null when the file exists but does not parse. */
function loadOrNull(): Project[] | null {
  if (!existsSync(REGISTRY_PATH)) return [];
  let projects: RawProject[];
  try {
    projects = JSON.parse(readFileSync(REGISTRY_PATH, "utf8")) as RawProject[];
  } catch {
    return null;
  }

  let anyMigrated = false;
  for (const project of projects) {
    if (!Array.isArray(project.sources)) {
      // Flat-model project — migrate to multi-source shape
      const sc = project.source_config;
      const root = project.root_path ?? "";
      const langs = project.languages ?? [];
      project.sources = [
        {
          source_id: "primary",
          source_config: (sc as Source["source_config"]) ?? {
            type: "code",
            root_path: root,
            languages: langs,
          },
          // No table_name: old shared tables are orphaned; fresh reindex needed
          last_indexed: project.last_indexed,
        },
      ];
      delete project.root_path;
      delete project.languages;
      delete project.source_config;
      delete project.last_indexed;
      anyMigrated = true;
      console.warn(
        `[scrybe] Migrated project '${project.id}' to multi-source model ` +
        `(source_id: "primary"). Run a full reindex to rebuild its vector table.`
      );
    }
  }

  if (anyMigrated) {
    save(projects as Project[]);
  }

  return projects as Project[];
}

function save(projects: Project[]): void {
  mkdirSync(dirname(REGISTRY_PATH), { recursive: true });
  const tmpPath = REGISTRY_PATH + ".tmp";
  writeFileSync(tmpPath, JSON.stringify(projects, null, 2), "utf8");
  try {
    renameSync(tmpPath, REGISTRY_PATH);
  } catch (err: any) {
    if (err.code === "EEXIST") {
      unlinkSync(REGISTRY_PATH);
      renameSync(tmpPath, REGISTRY_PATH);
    } else {
      throw err;
    }
  }
}

// ─── Project CRUD ─────────────────────────────────────────────────────────────

export function listProjects(): Project[] {
  return load();
}

/** Like `listProjects()`, but null when projects.json exists and cannot be parsed. */
export function listProjectsIfReadable(): Project[] | null {
  return loadOrNull();
}

export function getProject(id: string): Project | undefined {
  return load().find((p) => p.id === id);
}

export function addProject(project: Omit<Project, "sources"> & { sources?: Source[] }): void {
  const projects = load();
  if (projects.some((p) => p.id === project.id)) {
    throw new Error(`Project '${project.id}' already exists`);
  }
  projects.push({ ...project, sources: project.sources ?? [] });
  save(projects);
}

export function updateProject(
  id: string,
  fields: Partial<Omit<Project, "id" | "sources">>
): Project {
  const projects = load();
  const idx = projects.findIndex((p) => p.id === id);
  if (idx === -1) throw new Error(`Project '${id}' not found`);
  projects[idx] = { ...projects[idx], ...fields };
  save(projects);
  return projects[idx];
}

// ─── Project-removal hooks ─────────────────────────────────────────────────

type ProjectRemovedCallback = (projectId: string, jobsCancelled: number) => void;
const _projectRemovedCallbacks: ProjectRemovedCallback[] = [];

/**
 * Register a callback fired whenever removeProject completes.
 * Used by the daemon to emit SSE events and cancel idle-gc timers.
 */
export function onProjectRemoved(cb: ProjectRemovedCallback): void {
  _projectRemovedCallbacks.push(cb);
}

/**
 * Cascade-cancel all queued and running jobs for a project.
 * Called by removeProject before writing the updated projects.json.
 * Works both in-daemon (in-memory cancelJob + SQLite) and CLI (SQLite only).
 * Returns the count of jobs cancelled.
 */
async function cancelJobsForProject(projectId: string): Promise<number> {
  let cancelled = 0;
  try {
    const db = getDB();
    const orphans = db.prepare(
      "SELECT job_id, status FROM jobs WHERE project_id = ? AND status IN ('queued', 'running', 'paused', 'deferred_memory')"
    ).all(projectId) as Array<{ job_id: string; status: string }>;

    if (orphans.length === 0) return 0;

    const now = Date.now();

    // For running jobs: attempt in-memory abort (no-op outside daemon process)
    const runningIds = orphans.filter((j) => j.status === "running" || j.status === "paused").map((j) => j.job_id);
    if (runningIds.length > 0) {
      try {
        const { cancelJob } = await import("./jobs.js");
        for (const jobId of runningIds) {
          try { cancelJob(jobId); } catch { /* non-fatal */ }
        }
      } catch { /* jobs.js not available */ }
    }

    // Cancel all (queued + running) directly in SQLite
    for (const { job_id } of orphans) {
      try {
        db.prepare(
          "UPDATE jobs SET status='cancelled', error_message='project removed', finished_at=? WHERE job_id=?"
        ).run(now, job_id);
        cancelled++;
      } catch { /* non-fatal */ }
    }
  } catch { /* SQLite unavailable — non-fatal */ }
  return cancelled;
}

export async function removeProject(id: string): Promise<void> {
  const projects = load();
  const project = projects.find((p) => p.id === id);
  if (!project) throw new Error(`Project '${id}' not found`);

  // A1: cancel pending/running jobs before wiping data
  const jobsCancelled = await cancelJobsForProject(id);

  // Wipe branch_tags + hash files, then drop LanceDB table for each source
  for (const source of project.sources) {
    try {
      wipeSource(id, source.source_id);
    } catch (err) {
      console.warn(`[scrybe] Failed to wipe source '${source.source_id}':`, err);
    }
    if (source.table_name) {
      try {
        await dropTable(source.table_name);
      } catch (err) {
        console.warn(`[scrybe] Failed to drop table '${source.table_name}':`, err);
      }
    }
  }

  save(projects.filter((p) => p.id !== id));

  // Notify daemon-side hooks (SSE event, timer cleanup, etc.)
  for (const cb of _projectRemovedCallbacks) {
    try { cb(id, jobsCancelled); } catch { /* non-fatal */ }
  }
}

// ─── Source CRUD ──────────────────────────────────────────────────────────────

export function addSource(
  projectId: string,
  source: Omit<Source, "table_name" | "last_indexed">
): Source {
  const projects = load();
  const idx = projects.findIndex((p) => p.id === projectId);
  if (idx === -1) throw new Error(`Project '${projectId}' not found`);
  if (projects[idx].sources.some((s) => s.source_id === source.source_id)) {
    throw new Error(`Source '${source.source_id}' already exists in project '${projectId}'`);
  }
  const newSource: Source = { ...source };
  projects[idx].sources.push(newSource);
  save(projects);
  return newSource;
}

export function getSource(projectId: string, sourceId: string): Source | undefined {
  const project = getProject(projectId);
  return project?.sources.find((s) => s.source_id === sourceId);
}

export function updateSource(
  projectId: string,
  sourceId: string,
  fields: Partial<Source>
): Source {
  const projects = load();
  const pIdx = projects.findIndex((p) => p.id === projectId);
  if (pIdx === -1) throw new Error(`Project '${projectId}' not found`);
  const sIdx = projects[pIdx].sources.findIndex((s) => s.source_id === sourceId);
  if (sIdx === -1) throw new Error(`Source '${sourceId}' not found in project '${projectId}'`);
  projects[pIdx].sources[sIdx] = { ...projects[pIdx].sources[sIdx], ...fields };
  save(projects);
  return projects[pIdx].sources[sIdx];
}

export async function removeSource(projectId: string, sourceId: string): Promise<void> {
  const projects = load();
  const pIdx = projects.findIndex((p) => p.id === projectId);
  if (pIdx === -1) throw new Error(`Project '${projectId}' not found`);
  const source = projects[pIdx].sources.find((s) => s.source_id === sourceId);
  if (!source) throw new Error(`Source '${sourceId}' not found in project '${projectId}'`);

  try {
    wipeSource(projectId, sourceId);
  } catch (err) {
    console.warn(`[scrybe] Failed to wipe source '${sourceId}':`, err);
  }
  if (source.table_name) {
    try {
      await dropTable(source.table_name);
    } catch (err) {
      console.warn(`[scrybe] Failed to drop table '${source.table_name}':`, err);
    }
  }

  projects[pIdx].sources = projects[pIdx].sources.filter((s) => s.source_id !== sourceId);
  save(projects);
}

// ─── Embedding helpers ────────────────────────────────────────────────────────

/**
 * Resolve the embedding config for a source.
 *
 * When `config.json` is present, routes through the preset resolver using the
 * source's plugin profile to pick the correct slot (code_preset or text_preset).
 * When `config.json` is absent, falls back to the legacy global env var path.
 * The `source.embedding` per-source override field is no longer read here;
 * slice 6 migration will drop it from persisted JSON.
 */
export function resolveEmbeddingConfig(source: Source): EmbeddingConfig {
  let profile: "code" | "text";
  try {
    profile = getPlugin(source.source_config.type).embeddingProfile;
  } catch {
    profile = "code"; // unknown plugin type — assume code
  }

  const cfg = readScrybeConfig();
  if (cfg !== null) {
    const slot = profile === "code" ? "code_preset" : "text_preset";
    const presetName = cfg.assignments[slot];
    if (!presetName) {
      throw new Error(`scrybe is not configured — run 'scrybe init'`);
    }
    const resolved = resolvePreset(presetName, slot, cfg);
    return {
      base_url: resolved.base_url,
      model: resolved.model,
      dimensions: resolved.dim,
      // Store credentials in a synthetic env var name derived from the preset.
      // The embedder reads process.env[api_key_env]; we inject the resolved value there.
      api_key_env: _injectCredential(presetName, resolved.credentials),
      provider_type: resolved.provider === "local" ? "local" : "api",
      prompt_template: resolved.prompt_template,
      encoding_format: resolved.encoding_format,
      max_input_tokens: resolved.max_input_tokens,
    };
  }

  // Legacy path — config.json not present yet.
  if (profile === "code") {
    return {
      base_url: config.embeddingBaseUrl ?? "",
      model: config.embeddingModel,
      dimensions: config.embeddingDimensions,
      api_key_env: "SCRYBE_CODE_EMBEDDING_API_KEY",
      provider_type: config.embeddingProviderType,
    };
  } else {
    return {
      base_url: config.textEmbeddingBaseUrl ?? config.embeddingBaseUrl ?? "",
      model: config.textEmbeddingModel,
      dimensions: config.textEmbeddingDimensions,
      api_key_env: process.env.SCRYBE_KNOWLEDGE_EMBEDDING_API_KEY ? "SCRYBE_KNOWLEDGE_EMBEDDING_API_KEY" : "SCRYBE_CODE_EMBEDDING_API_KEY",
      provider_type: config.textEmbeddingProviderType,
    };
  }
}

/**
 * Injects a resolved credential value into process.env under a synthetic key
 * and returns that key name. This bridges the preset resolver (which returns
 * the resolved credential value) with the embedder (which reads process.env[api_key_env]).
 *
 * The synthetic key is `SCRYBE_PRESET_<normalized-preset-name>` and is written
 * once per process invocation. Subsequent calls with the same preset name are
 * idempotent (value already in env).
 */
function _injectCredential(presetName: string, credentials: string): string {
  const envKey = `SCRYBE_PRESET_${presetName.toUpperCase().replace(/[^A-Z0-9]/g, "_")}`;
  if (!(envKey in process.env)) {
    process.env[envKey] = credentials;
  }
  return envKey;
}

/**
 * Assign a deterministic table name to a source (if not already set) and persist it.
 * Table name = "{prefix}_{sha256(projectId:sourceId:model:dims).slice(0,12)}"
 * This is immutable once assigned — changing embedding config creates a new source/table.
 */
export function assignTableName(projectId: string, source: Source): Source {
  if (source.table_name) return source;

  const emb = resolveEmbeddingConfig(source);
  let profile: "code" | "text";
  try {
    profile = getPlugin(source.source_config.type).embeddingProfile;
  } catch {
    profile = "code";
  }
  const prefix = profile === "code" ? "code" : "knowledge";
  const key = `${projectId}:${source.source_id}:${emb.model}:${emb.dimensions}`;
  const hash = createHash("sha256").update(key).digest("hex").slice(0, 12);
  const table_name = `${prefix}_${hash}`;

  return updateSource(projectId, source.source_id, { table_name });
}

/**
 * Check whether a source can be searched right now.
 * Returns { ok: true } or { ok: false, reason: string }.
 *
 * When config.json is present, checks the assigned preset's credential without
 * resolving it (to avoid throwing on missing vars). Local-provider presets are
 * always searchable. API presets require the referenced env var to be set.
 */
export function isSearchable(source: Source): { ok: boolean; reason?: string } {
  if (!source.table_name) {
    return { ok: false, reason: "Never indexed — run a full index first" };
  }

  const cfg = readScrybeConfig();
  if (cfg !== null) {
    let profile: "code" | "text";
    try {
      profile = getPlugin(source.source_config.type).embeddingProfile;
    } catch {
      profile = "code";
    }
    const slot = profile === "code" ? "code_preset" : "text_preset";
    const presetName = cfg.assignments[slot];
    if (!presetName) {
      return { ok: false, reason: "scrybe is not configured — run 'scrybe init'" };
    }
    const preset = cfg.embedding_presets[presetName];
    if (!preset) {
      return { ok: false, reason: `Preset "${presetName}" not found in config — run 'scrybe init'` };
    }
    if (preset.provider === "local") return { ok: true };

    // Determine the credential env var name from the raw credentials field.
    const rawCred = preset.credentials_from
      ? cfg.embedding_presets[preset.credentials_from]?.credentials
      : preset.credentials;
    if (!rawCred) return { ok: true }; // no credentials field — provider uses none

    // Extract VAR name from "${VAR}" pattern, or treat as literal.
    const match = rawCred.match(/^\$\{([A-Z_][A-Z0-9_]*)\}$/);
    if (!match) return { ok: true }; // literal credential — always present

    const envVarName = match[1];
    if (!process.env[envVarName]) {
      return {
        ok: false,
        reason:
          `Requires env var ${envVarName} (model: ${preset.model}) — ` +
          `not set in current environment${daemonEnvRefRemedy(envVarName)}`,
      };
    }
    return { ok: true };
  }

  // Legacy path — config.json not present yet.
  const emb = resolveEmbeddingConfig(source);
  if (emb.provider_type === "local") return { ok: true };
  const key = process.env[emb.api_key_env] ?? "";
  if (!key) {
    return {
      ok: false,
      reason:
        `Requires env var ${emb.api_key_env} (model: ${emb.model}) — ` +
        `not set in current environment`,
    };
  }
  return { ok: true };
}
