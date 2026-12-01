/**
 * Paging through a cursor-based list: a stack of the cursors that led to the current page,
 * and the buttons that move one page back or forward along it.
 */
import { useState } from 'preact/hooks';

export function useCursorPager() {
  const [cursors, setCursors] = useState<string[]>([]);
  const cursor = cursors[cursors.length - 1];
  const resetPaging = () => setCursors([]);
  const pager = (next: string | null | undefined, onRefresh: () => void) => (
    <div class="form-actions pager">
      {cursors.length > 0 && (
        <button type="button" class="button button-small" onClick={() => setCursors((c) => c.slice(0, -1))}>
          Newer
        </button>
      )}
      {next && (
        <button type="button" class="button button-small" onClick={() => setCursors((c) => [...c, next])}>
          Older
        </button>
      )}
      <button type="button" class="button button-small button-quiet" onClick={onRefresh}>
        Refresh
      </button>
    </div>
  );
  return { cursor, resetPaging, pager };
}
