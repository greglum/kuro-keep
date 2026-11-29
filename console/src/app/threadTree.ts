import type { ThreadMessage } from '../lib/types.ts';

/**
 * Resolve the active conversation branch and validated parent ID from root to `leafId`. When
 * `leafId` is null or no longer present in the loaded messages, `parentId` resets to `null` and
 * traversal falls back to the latest message so display and submission always match. Stops if
 * parent links form a cycle.
 */
export function resolveBranch(
  messages: ThreadMessage[],
  leafId: string | null,
): { messages: ThreadMessage[]; parentId: string | null } {
  if (messages.length === 0) return { messages: [], parentId: null };
  const byId = new Map(messages.map((m) => [m.id, m]));
  const selected = leafId ? byId.get(leafId) : undefined;
  let cur: ThreadMessage | undefined = selected ?? messages.at(-1);
  const chain: ThreadMessage[] = [];
  const seen = new Set<string>();
  while (cur && !seen.has(cur.id)) {
    seen.add(cur.id);
    chain.push(cur);
    cur = cur.parent_id ? byId.get(cur.parent_id) : undefined;
  }
  return {
    messages: chain.toReversed(),
    parentId: selected ? selected.id : null,
  };
}

export function branchMessages(messages: ThreadMessage[], leafId: string | null): ThreadMessage[] {
  return resolveBranch(messages, leafId).messages;
}

/**
 * Determine whether the current thread's live/settled reply or notice belongs to the active
 * thread. Rendering outside `<Show>` ensures a 404 or failed detail refresh does not hide an
 * unsaved reply while preventing stale output from showing after switching threads.
 */
export function shouldShowThreadStream(
  streamThreadId: string,
  activeThreadId: string,
  phase: string,
  notice: string,
): boolean {
  return streamThreadId === activeThreadId && (phase !== 'idle' || notice.length > 0);
}
