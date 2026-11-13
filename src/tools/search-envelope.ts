const TAG = Symbol.for("scrybe.search-envelope");

/** What the search handlers return: results plus an optional index note. */
export class SearchEnvelope<T = unknown> {
  readonly [TAG] = true;
  constructor(readonly results: T[], readonly note?: string) {}
}

/** Request header a caller sends to receive the tagged envelope over /mcp/rpc. */
export const ENVELOPE_HEADER = "x-scrybe-envelope";

export interface WireEnvelope<T = unknown> {
  scrybe_envelope: 1;
  results: T[];
  note?: string;
}

export function isSearchEnvelope(value: unknown): value is SearchEnvelope {
  return !!value && typeof value === "object" && (value as Record<symbol, unknown>)[TAG] === true;
}

export function isWireEnvelope(value: unknown): value is WireEnvelope {
  return !!value && typeof value === "object" && (value as { scrybe_envelope?: unknown }).scrybe_envelope === 1
    && Array.isArray((value as { results?: unknown }).results);
}

/** The /mcp/rpc payload: the tagged envelope for callers that announced support, else the bare array. */
export function toRpcPayload(value: unknown, announced: boolean): unknown {
  if (!isSearchEnvelope(value)) return value;
  if (!announced) return value.results;
  return { scrybe_envelope: 1, results: value.results, ...(value.note && { note: value.note }) } satisfies WireEnvelope;
}

export interface McpTextBlock { type: "text"; text: string }

/** One pretty-printed JSON block, plus a second text block when the value carries an index note. */
export function toMcpContent(data: unknown): { content: McpTextBlock[] } {
  const envelope = isSearchEnvelope(data) || isWireEnvelope(data) ? data : undefined;
  const body: McpTextBlock = { type: "text", text: JSON.stringify(envelope ? envelope.results : data, null, 2) };
  return { content: envelope?.note ? [body, { type: "text", text: envelope.note }] : [body] };
}
