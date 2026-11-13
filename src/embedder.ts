import OpenAI from "openai";
import type { EmbeddingConfig } from "./types.js";
import { embedLocalBatched, embedLocalQuery, isEmbedWorkerEnabled, isLocalModelCached, type LocalBatchHooks, type ModelDownloadProgress } from "./local-embedder.js";
import { embedLocalBatchedViaWorker } from "./embed-worker-client.js";

// Default character limit proxy for token truncation (~4 chars/token, 8000 tokens).
// Used for API providers (Voyage, OpenAI) that have large context windows.
const DEFAULT_MAX_CHARS = 32_000;

/**
 * Derive the character cap for a given embedding config.
 * When max_input_tokens is set, returns max_input_tokens * 4 (the chars/4 heuristic reversed).
 * Otherwise falls back to the legacy 32_000-char default.
 */
export function getCharCap(embConfig: EmbeddingConfig): number {
  if (embConfig.max_input_tokens !== undefined) {
    return embConfig.max_input_tokens * 4;
  }
  return DEFAULT_MAX_CHARS;
}

/** Mutable state carried across batch iterations within a single indexing run. */
export interface HalvingSession {
  effectiveBatchSize: number;
  maxFailed: number | null;
  halved: boolean;
}

function truncate(text: string, maxChars: number): string {
  return text.length > maxChars ? text.slice(0, maxChars) : text;
}

// A custom base_url provider's error response is untrusted text — if it ever
// echoes the Authorization header back (misconfigured proxy, buggy
// OpenAI-compatible server), that shouldn't propagate into a thrown Error
// that CLI/MCP error handlers print to the terminal or return to a caller.
function redactApiKey(text: string, embConfig: EmbeddingConfig): string {
  const key = process.env[embConfig.api_key_env];
  return key ? text.split(key).join("[redacted]") : text;
}

// Client cache keyed by "{base_url}:{api_key_env}" to avoid recreating on every call
const _clients = new Map<string, OpenAI>();

function getClient(embConfig: EmbeddingConfig): OpenAI {
  const cacheKey = `${embConfig.base_url ?? ""}:${embConfig.api_key_env}`;
  const cached = _clients.get(cacheKey);
  if (cached) return cached;

  const apiKey = process.env[embConfig.api_key_env] ?? "";
  if (!apiKey) {
    throw new Error(
      `No API key found. Set ${embConfig.api_key_env} to use model "${embConfig.model}".`
    );
  }

  const opts: ConstructorParameters<typeof OpenAI>[0] = { apiKey };
  if (embConfig.base_url) opts.baseURL = embConfig.base_url;
  const client = new OpenAI(opts);
  _clients.set(cacheKey, client);
  return client;
}

async function embedTextsOnce(texts: string[], embConfig: EmbeddingConfig): Promise<number[][]> {
  const client = getClient(embConfig);
  const maxChars = getCharCap(embConfig);

  const response = await client.embeddings.create({
    model: embConfig.model,
    input: texts.map((t) => truncate(t, maxChars)),
    // The SDK defaults to base64 for backward compatibility. Some local
    // OpenAI-compatible servers return JSON float arrays instead; presets can
    // opt into that representation without changing catalog providers.
    ...(embConfig.encoding_format === "float" ? { encoding_format: "float" } : {}),
  });
  const sorted = response.data
    .sort((a, b) => a.index - b.index)
    .map((item) => item.embedding);

  if (sorted.length === 0 || sorted.some((vector) =>
    !Array.isArray(vector) || vector.length === 0 ||
    vector.some((value) => typeof value !== "number" || !Number.isFinite(value))
  )) {
    throw new Error(
      `Embedding encoding mismatch for model "${embConfig.model}". ` +
      `Expected finite numeric arrays${embConfig.encoding_format === "float" ? ' for encoding_format:"float"' : " after base64 decoding"}. ` +
      `Check the endpoint's response encoding before changing dimensions.`
    );
  }

  const actual = sorted[0]?.length;
  if (actual && actual !== embConfig.dimensions) {
    const encodingHint = embConfig.encoding_format !== "float" && actual * 4 === embConfig.dimensions
      ? 'The endpoint may have returned float arrays to the SDK\'s base64 request. Set encoding_format:"float" on this custom preset and retry before changing dimensions.'
      : "Check the model and response encoding before changing the configured dimensions.";
    throw new Error(
      `Embedding model "${embConfig.model}" returned ${actual}d vectors ` +
      `but config expects ${embConfig.dimensions}d. ` +
      encodingHint
    );
  }

  return sorted;
}

async function embedTexts(texts: string[], embConfig: EmbeddingConfig): Promise<number[][]> {
  if (texts.length === 0) return [];
  let delay = parseInt(process.env["SCRYBE_EMBED_RETRY_DELAY_MS"] ?? "5000", 10);
  for (let attempt = 0; attempt < 5; attempt++) {
    try {
      return await embedTextsOnce(texts, embConfig);
    } catch (err: unknown) {
      const status =
        (err as { status?: number })?.status ??
        (err instanceof Error && /429/.test(err.message) ? 429 : 0);
      if (status === 429 && attempt < 4) {
        await new Promise((r) => setTimeout(r, delay));
        delay *= 2;
        continue;
      }
      const rawBody =
        (err as { error?: { message?: string } })?.error?.message ??
        (err instanceof Error ? err.message : String(err)) ??
        "(no body)";
      const body = redactApiKey(rawBody, embConfig);
      throw new Error(`Embedding API error (HTTP ${status || "unknown"}): ${body}`, { cause: err });
    }
  }
  /* istanbul ignore next */
  throw new Error("embedTexts: exceeded retry limit");
}

function isBatchTooLargeError(err: unknown): boolean {
  const status = (err as { status?: number })?.status;
  if (status === 400 || status === 413) return true;
  const msg = err instanceof Error ? err.message : String(err);
  return /HTTP (400|413)/.test(msg);
}

async function embedWithHalving(
  texts: string[],
  embConfig: EmbeddingConfig,
  session: HalvingSession
): Promise<number[][]> {
  try {
    return await embedTexts(texts, embConfig);
  } catch (err) {
    if (!isBatchTooLargeError(err)) throw err;

    if (texts.length === 1) {
      throw Object.assign(
        new Error("bad_chunk: single chunk rejected by embedding API"),
        { cause: err, error_type: "bad_chunk" }
      );
    }

    if (!session.halved) {
      session.maxFailed = texts.length;
      session.effectiveBatchSize = Math.max(1, Math.floor(texts.length / 2));
      session.halved = true;
    }

    const mid = Math.floor(texts.length / 2);
    const left = await embedWithHalving(texts.slice(0, mid), embConfig, session);
    const right = await embedWithHalving(texts.slice(mid), embConfig, session);
    return [...left, ...right];
  }
}

export async function embedBatched(
  texts: string[],
  embConfig: EmbeddingConfig,
  batchSize: number,
  batchDelayMs: number,
  session?: HalvingSession,
  onDownloadProgress?: (progress: ModelDownloadProgress) => void,
  hooks?: LocalBatchHooks,
): Promise<number[][]> {
  if (embConfig.provider_type === "local") {
    const opts = { modelId: embConfig.model, dimensions: embConfig.dimensions, prompt_template: embConfig.prompt_template, maxChars: embConfig.max_input_tokens !== undefined ? embConfig.max_input_tokens * 4 : undefined };
    const embed = isEmbedWorkerEnabled() ? embedLocalBatchedViaWorker : embedLocalBatched;
    return embed(texts, opts, batchSize, onDownloadProgress, hooks);
  }
  const results: number[][] = [];
  for (let i = 0; i < texts.length; ) {
    const thisBatch = session?.effectiveBatchSize ?? batchSize;
    if (i > 0 && batchDelayMs > 0) {
      await new Promise((r) => setTimeout(r, batchDelayMs));
    }
    await hooks?.beforeMicroBatch?.();
    const batch = texts.slice(i, i + thisBatch);
    if (session) {
      results.push(...await embedWithHalving(batch, embConfig, session));
    } else {
      results.push(...await embedTexts(batch, embConfig));
    }
    i += batch.length;
  }
  return results;
}

export async function embedQuery(query: string, embConfig: EmbeddingConfig): Promise<number[]> {
  if (embConfig.provider_type === "local") {
    // Fail fast if the local model is not yet downloaded — avoids a silent ~130 MB network
    // pull at search time. The model is downloaded during the first index (or via `init`).
    if (!isLocalModelCached(embConfig.model)) {
      const err = new Error(
        `LOCAL_MODEL_NOT_READY: Local embedding model "${embConfig.model}" is not downloaded yet. ` +
        `Run an index first (scrybe index -P <project-id>) or use the MCP \`init\` tool to set up and download the model.`
      ) as Error & { error_type: string };
      err.error_type = "local_model_not_ready";
      throw err;
    }
    return embedLocalQuery(query, { modelId: embConfig.model, dimensions: embConfig.dimensions, prompt_template: embConfig.prompt_template });
  }
  const [embedding] = await embedTexts([query], embConfig);
  return embedding;
}

export function resetEmbedderClientCache(): void {
  _clients.clear();
}
