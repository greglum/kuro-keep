import type { ThreadMessage } from '../lib/types.ts';

/**
 * Reconstruct the active conversation branch from root to `leafId`. When `leafId` is null or no
 * longer present in the loaded messages, fall back to the latest message so non-empty threads do
 * not appear empty. Stops if parent links form a cycle.
 */
export function branchMessages(messages: ThreadMessage[], leafId: string | null): ThreadMessage[] {
  if (messages.length === 0) return [];
  const byId = new Map(messages.map((m) => [m.id, m]));
  let cur: ThreadMessage | undefined = (leafId ? byId.get(leafId) : undefined) ?? messages.at(-1);
  const chain: ThreadMessage[] = [];
  const seen = new Set<string>();
  while (cur && !seen.has(cur.id)) {
    seen.add(cur.id);
    chain.push(cur);
    cur = cur.parent_id ? byId.get(cur.parent_id) : undefined;
  }
  return chain.toReversed();
}
