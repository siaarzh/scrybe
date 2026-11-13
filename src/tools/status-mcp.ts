/**
 * MCP tool: status
 *
 * Quick state snapshot — config present? daemon running + version?
 * Embedding provider/model configured? Does NOT run the full check suite;
 * for a deep health report use the `doctor` tool instead.
 */

import type { Tool } from "./types.js";
import { getCoverage, getCoverageTree, type CoverageEntry, type CoverageTree } from "../coverage.js";

// ─── Output type ──────────────────────────────────────────────────────────────

export interface StatusOutput {
  /** Scrybe version from package.json. */
  version: string;
  /** True when config.json exists, including when it is malformed. */
  config_present: boolean;
  /** True when the daemon pidfile exists and the process is alive. */
  daemon_running: boolean;
  /** Daemon PID when running, otherwise null. */
  daemon_pid: number | null;
  /** Daemon HTTP port when running, otherwise null. */
  daemon_port: number | null;
  /** Daemon version string reported by /health, or null when not reachable. */
  daemon_version: string | null;
  /** Embedding provider type for code sources: "local" | "api". */
  code_provider_type: string;
  /** Embedding model for code sources. */
  code_model: string;
  /** Embedding provider type for knowledge sources: "local" | "api". */
  text_provider_type: string;
  /** Embedding model for knowledge sources. */
  text_model: string;
  /** True when the assigned code preset's credential resolves, or it uses the local embedder. */
  api_key_present: boolean;
  /** True when there is a config error (misconfigured provider). */
  config_error: boolean;
  /** Config error message when config_error is true, otherwise null. */
  config_error_message: string | null;
  /** Credential resolution error, independent of JSON and preset validity. */
  credential_error_message: string | null;
  coverage: CoverageEntry[];
  coverage_tree?: CoverageTree | { error: string };
}

export interface StatusInput {
  tree?: { project_id: string; source_id: string; branch?: string; depth?: number };
}

// ─── Tool definition ──────────────────────────────────────────────────────────

export const statusTool: Tool<StatusInput, StatusOutput> = {
  spec: {
    name: "status",
    description:
      "Return a quick scrybe status snapshot: config present, daemon running, " +
      "embedding provider/model, API key presence, and index coverage by source and branch. " +
      "The optional tree shows folder counts and missing code files. " +
      "This read-only call does not validate credentials or run checks. " +
      "For a full health check with remediation advice, use the `doctor` tool instead.",
    inputSchema: {
      type: "object",
      properties: { tree: {
        type: "object", description: "Optional per-folder coverage for a code source",
        properties: {
          project_id: { type: "string" }, source_id: { type: "string" },
          branch: { type: "string" }, depth: { type: "integer", default: 2 },
        },
        required: ["project_id", "source_id"],
      } },
      required: [],
    },
    annotations: { readOnlyHint: true, openWorldHint: false },
  },

  handler: async (input) => {
    // Lazy-load all state sources to avoid forcing heavy modules at parse time
    const { VERSION } = await import("../config.js");
    const { configuredEmbeddingStatus } = await import("../embedding-status.js");
    const { readPidfile, isDaemonRunning } = await import("../daemon/pidfile.js");

    const embeddingStatus = configuredEmbeddingStatus();

    // Daemon state (quick: pid alive check only, no HTTP probe)
    const pidData = readPidfile();
    let daemonRunning = false;
    let daemonPid: number | null = null;
    let daemonPort: number | null = null;
    let daemonVersion: string | null = null;

    if (pidData) {
      const { running } = await isDaemonRunning();
      if (running) {
        daemonRunning = true;
        daemonPid = pidData.pid;
        daemonPort = pidData.port;
        // Best-effort HTTP version probe (short timeout)
        try {
          // codeql[js/file-access-to-http] -- loopback only; port from pidfile owned by current user
          const res = await fetch(`http://127.0.0.1:${pidData.port}/health`, {
            signal: AbortSignal.timeout(2000),
          });
          if (res.ok) {
            const body = await res.json() as { version?: string };
            daemonVersion = body.version ?? null;
          }
        } catch {
          // Daemon running per pidfile but HTTP not reachable — leave daemonVersion null
        }
      }
    }

    let coverageTree: StatusOutput["coverage_tree"];
    if (input.tree) {
      try { coverageTree = await getCoverageTree(input.tree); }
      catch (error) { coverageTree = { error: (error as Error).message }; }
    }
    return {
      version: VERSION,
      daemon_running: daemonRunning,
      daemon_pid: daemonPid,
      daemon_port: daemonPort,
      daemon_version: daemonVersion,
      ...embeddingStatus,
      coverage: getCoverage(),
      ...(coverageTree && { coverage_tree: coverageTree }),
    };
  },
};
