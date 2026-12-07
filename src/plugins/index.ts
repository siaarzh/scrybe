import { CodePlugin } from "./code.js";
import { GitLabIssuesPlugin } from "./gitlab-issues.js";
import { GitHubIssuesPlugin } from "./github-issues.js";
import { ForgejoIssuesPlugin } from "./forgejo-issues.js";
import type { SourcePlugin } from "./base.js";
import type { Project, Source } from "../types.js";
import type { AnyChunk } from "./base.js";

const gitlabPlugin = new GitLabIssuesPlugin();
const githubPlugin = new GitHubIssuesPlugin();
const forgejoPlugin = new ForgejoIssuesPlugin();

function pluginFor(source: Source): SourcePlugin {
  const provider = (source.source_config as { provider?: string }).provider;
  if (provider === "github") return githubPlugin;
  if (provider === "forgejo") return forgejoPlugin;
  return gitlabPlugin;
}

/**
 * Provider-aware router for ticket sources.
 * Dispatches scanSources/fetchChunks to the gitlab, github or forgejo plugin based on
 * source_config.provider (default: "gitlab" for back-compat).
 */
const ticketRouter: SourcePlugin = {
  type: "ticket",
  embeddingProfile: "text",

  scanSources(project: Project, source: Source, cursor?: string | null): Promise<Record<string, string>> {
    return pluginFor(source).scanSources(project, source, cursor);
  },

  async *fetchChunks(project: Project, source: Source, changed: Set<string>): AsyncGenerator<AnyChunk> {
    yield* pluginFor(source).fetchChunks(project, source, changed);
  },
};

const registry: Record<string, SourcePlugin> = {
  code: new CodePlugin(),
  ticket: ticketRouter,
};

export function getPlugin(type: string): SourcePlugin {
  const plugin = registry[type];
  if (!plugin) throw new Error(`No plugin registered for source type "${type}"`);
  return plugin;
}

/** Register a plugin at runtime (used by future knowledge plugins). */
export function registerPlugin(plugin: SourcePlugin): void {
  registry[plugin.type] = plugin;
}
