/**
 * Which pinned upstream MCP tools can be approved together, and the body of
 * `POST /admin/mcp-upstreams/{id}/approve-tools`. Kept free of Preact so `npm test` runs it.
 */

/** The server's cap on one bulk approval. */
export const MAX_BULK = 200;

export interface ReviewedRow {
  tool_name: string;
  definition_sha256: string;
  upstream_updated_at: string;
  approved: boolean;
  removed_upstream: boolean;
  schema_supported?: boolean;
}

/** Selected tool names, each with the review it was ticked under (`reviewOf`). */
export type Selection = ReadonlyMap<string, string>;

/** What the operator saw. A new definition or registration revision makes a tick stale. */
export const reviewOf = (t: ReviewedRow) => `${t.upstream_updated_at}\n${t.definition_sha256}`;

export function isBulkEligible(t: ReviewedRow, upstreamUpdatedAt: string): boolean {
  return !t.approved && !t.removed_upstream && t.schema_supported !== false && t.upstream_updated_at === upstreamUpdatedAt;
}

/** The ticked tools that are still eligible and unchanged, each once, up to the server's cap. */
export function selectedTools<T extends ReviewedRow>(tools: T[], selection: Selection, upstreamUpdatedAt: string): T[] {
  const chosen = new Map<string, T>();
  for (const t of tools) {
    if (isBulkEligible(t, upstreamUpdatedAt) && selection.get(t.tool_name) === reviewOf(t)) chosen.set(t.tool_name, t);
  }
  return [...chosen.values()].slice(0, MAX_BULK);
}

export function selectAll(tools: ReviewedRow[], upstreamUpdatedAt: string): Selection {
  return new Map(
    tools.filter((t) => isBulkEligible(t, upstreamUpdatedAt)).map((t) => [t.tool_name, reviewOf(t)]),
  );
}

/** Drop ticks whose tool is gone, ineligible, or changed since it was ticked. */
export function pruneSelection(tools: ReviewedRow[], selection: Selection, upstreamUpdatedAt: string): Selection {
  if (selection.size === 0) return selection;
  const eligible = new Map<string, string>();
  for (const t of tools) {
    if (isBulkEligible(t, upstreamUpdatedAt)) eligible.set(t.tool_name, reviewOf(t));
  }
  const next = new Map<string, string>();
  for (const [name, review] of selection) {
    if (eligible.get(name) === review) next.set(name, review);
  }
  return next.size === selection.size ? selection : next;
}

export function bulkApproveBody(chosen: ReviewedRow[], upstreamUpdatedAt: string) {
  return {
    expected_upstream_updated_at: upstreamUpdatedAt,
    tools: chosen.map((t) => ({ tool_name: t.tool_name, expected_sha256: t.definition_sha256 })),
  };
}
