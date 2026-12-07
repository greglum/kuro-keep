/**
 * Paging through a cursor-based list: a stack of the cursors that led to the current page,
 * and the buttons that move one page back or forward along it.
 */
import { useEffect, useState } from 'preact/hooks';
import { recordsLoaderKey, request, type Page } from '../lib/api.ts';
import { useLoad } from '../lib/hooks.ts';

interface PagerOptions {
  /** Paging starts over on page one whenever this value changes (for example, the selected corpus). */
  scope?: string;
  /** Button labels. Lists sorted newest first keep the defaults. */
  back?: string;
  forward?: string;
}

export function useCursorPager({ scope = '', back = 'Newer', forward = 'Older' }: PagerOptions = {}) {
  const [stack, setStack] = useState<{ scope: string; cursors: string[] }>({ scope, cursors: [] });
  const cursors = stack.scope === scope ? stack.cursors : [];
  // Forget the old scope's pages, so coming back to it also starts on page one.
  useEffect(() => setStack((s) => (s.scope === scope ? s : { scope, cursors: [] })), [scope]);
  const cursor = cursors[cursors.length - 1];
  const move = (change: (c: string[]) => string[]) =>
    setStack((s) => ({ scope, cursors: change(s.scope === scope ? s.cursors : []) }));
  const resetPaging = () => setStack({ scope, cursors: [] });
  const pager = (next: string | null | undefined, onRefresh?: () => void) => {
    if (cursors.length === 0 && !next && !onRefresh) return null;
    return (
      <div class="form-actions pager">
        {cursors.length > 0 && (
          <button type="button" class="button button-small" onClick={() => move((c) => c.slice(0, -1))}>
            {back}
          </button>
        )}
        {next && (
          <button type="button" class="button button-small" onClick={() => move((c) => [...c, next])}>
            {forward}
          </button>
        )}
        {onRefresh && (
          <button type="button" class="button button-small button-quiet" onClick={onRefresh}>
            Refresh
          </button>
        )}
      </div>
    );
  };
  return { cursor, firstPage: cursors.length === 0, resetPaging, pager };
}

export function usePaged<T>(path: string, query: Record<string, string | number | undefined>, limit = 50) {
  const { cursor, firstPage, resetPaging, pager: renderPager } = useCursorPager();
  const fullQuery = { ...query, limit, cursor };
  const key = recordsLoaderKey(path, fullQuery);
  const [load, reload] = useLoad(key, (signal) => request<Page<T>>(path, { signal, query: fullQuery }));
  const pager = (next: string | null | undefined) => renderPager(next, reload);
  return { load, reload, firstPage, pager, resetPaging };
}
