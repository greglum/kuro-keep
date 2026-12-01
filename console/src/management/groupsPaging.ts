/**
 * Cursor-based paging helpers for GroupsView (groups and group members).
 * Kept free of Preact so `npm test` runs page-two continuation, reset, and error retention.
 */
import { nextCursor, request, type ApiError, type Page as ListPage } from '../lib/api.ts';
import { count } from '../lib/format.ts';
import { asApiError, type Load } from '../lib/loadState.ts';

export const GROUPS_PAGE_LIMIT = 200;
export const MEMBERS_PAGE_LIMIT = 500;

export interface PagedData<T> {
  key: string;
  items: T[];
  nextCursor: string | null;
  pages: number;
  moreError: ApiError | null;
}

export interface MoreSlice<T> {
  key: string;
  base: PagedData<T> | null;
  items: T[];
  nextCursor: string | null;
  pages: number;
  status: 'idle' | 'loading' | 'error';
  error: ApiError | null;
  lastAdded: number | null;
}

export function emptyMoreSlice<T>(key = ''): MoreSlice<T> {
  return {
    key,
    base: null,
    items: [],
    nextCursor: null,
    pages: 0,
    status: 'idle',
    error: null,
    lastAdded: null,
  };
}

export function mergePageItems<T>(
  existing: readonly T[],
  incoming: readonly T[],
  keyOf: (item: T) => string,
): { items: T[]; added: number } {
  const seen = new Set(existing.map(keyOf));
  const merged = existing.slice();
  let added = 0;
  for (const item of incoming) {
    const k = keyOf(item);
    if (seen.has(k)) continue;
    seen.add(k);
    merged.push(item);
    added += 1;
  }
  return { items: merged, added };
}

export function nextPageCursor(page: ListPage<unknown>, sentCursor?: string): string | null {
  const next = nextCursor(page);
  if (!next || next === sentCursor) return null;
  return next;
}

/**
 * Load page 1 (and re-fetch up to `targetPages` pages when refreshing an already-expanded list).
 * Page 1 failures reject so `<Show>` renders the full error state. Later-page failures keep
 * already-loaded rows and attach `moreError` so the operator can retry without losing rows.
 */
export async function loadPagedList<T>(
  key: string,
  path: string,
  limit: number,
  targetPages: number,
  keyOf: (item: T) => string,
  signal: AbortSignal,
): Promise<{ data: PagedData<T>; requestId: string }> {
  const first = await request<ListPage<T>>(path, { signal, query: { limit } });
  let items = first.data.items.slice();
  let cursor = nextPageCursor(first.data);
  let pages = 1;
  let moreError: ApiError | null = null;
  let requestId = first.requestId;

  while (pages < targetPages && cursor !== null) {
    const sent = cursor;
    try {
      const next = await request<ListPage<T>>(path, { signal, query: { limit, cursor: sent } });
      requestId = next.requestId || requestId;
      items = mergePageItems(items, next.data.items, keyOf).items;
      cursor = nextPageCursor(next.data, sent);
      pages += 1;
    } catch (err) {
      if (signal.aborted) throw err;
      moreError = asApiError(err);
      break;
    }
  }

  return {
    data: { key, items, nextCursor: cursor, pages, moreError },
    requestId,
  };
}

/** Resolve the active slice for `key`, ignoring any stale extension from another key or older reload. */
export function activePagedSlice<T>(base: PagedData<T>, more: MoreSlice<T>, key: string): MoreSlice<T> {
  if (more.key === key && more.base === base) return more;
  return {
    key,
    base,
    items: base.items,
    nextCursor: base.nextCursor,
    pages: base.pages,
    status: base.moreError ? 'error' : 'idle',
    error: base.moreError,
    lastAdded: null,
  };
}

/** Never expose rows or cursors from a prior key before useLoad transitions to loading. */
export function resolvePagedLoad<T>(raw: Load<PagedData<T>>, more: MoreSlice<T>, key: string): Load<MoreSlice<T>> {
  if (raw.status !== 'ok') return raw;
  if (raw.data.key !== key) return { status: 'loading' };
  return { status: 'ok', data: activePagedSlice(raw.data, more, key), requestId: raw.requestId };
}

/** Load the next continuation page onto `current`, preserving loaded rows if the request fails. */
export async function fetchNextPage<T>(
  current: MoreSlice<T>,
  path: string,
  limit: number,
  keyOf: (item: T) => string,
  signal: AbortSignal,
): Promise<MoreSlice<T>> {
  const sent = current.nextCursor;
  if (!sent) return current;
  try {
    const res = await request<ListPage<T>>(path, { signal, query: { limit, cursor: sent } });
    const merged = mergePageItems(current.items, res.data.items, keyOf);
    return {
      key: current.key,
      base: current.base,
      items: merged.items,
      nextCursor: nextPageCursor(res.data, sent),
      pages: current.pages + 1,
      status: 'idle',
      error: null,
      lastAdded: merged.added,
    };
  } catch (err) {
    if (signal.aborted) throw err;
    return {
      ...current,
      status: 'error',
      error: asApiError(err),
      lastAdded: null,
    };
  }
}

export function loadingMoreSlice<T>(cur: MoreSlice<T>): MoreSlice<T> {
  return { ...cur, status: 'loading', error: null, lastAdded: null };
}

export function pagerStatusText(noun: string, plural: string, total: number, lastAdded: number | null): string {
  if (lastAdded === null) return '';
  if (lastAdded === 0) return `No more ${plural} to load. ${count(total)} shown.`;
  return `Loaded ${count(lastAdded)} more ${lastAdded === 1 ? noun : plural}. ${count(total)} shown.`;
}

export class PageTracker<T> {
  key = '';
  pages = 1;
  private gen = 0;
  private ctrl: AbortController | null = null;

  reset(key: string): void {
    this.key = key;
    this.pages = 1;
    this.abort();
  }

  abort(): void {
    this.gen += 1;
    this.ctrl?.abort();
    this.ctrl = null;
  }

  loadInitial(
    key: string,
    path: string | null,
    limit: number,
    keyOf: (item: T) => string,
    signal: AbortSignal,
  ): Promise<{ data: PagedData<T>; requestId: string }> {
    if (!path) {
      return Promise.resolve({ data: { key, items: [], nextCursor: null, pages: 1, moreError: null }, requestId: '' });
    }
    return loadPagedList(key, path, limit, this.key === key ? this.pages : 1, keyOf, signal);
  }

  async loadMore(
    cur: MoreSlice<T>,
    path: string,
    limit: number,
    keyOf: (item: T) => string,
    onResult: (next: MoreSlice<T>) => void,
  ): Promise<void> {
    this.abort();
    const ctrl = new AbortController();
    this.ctrl = ctrl;
    const gen = this.gen;
    try {
      const next = await fetchNextPage(cur, path, limit, keyOf, ctrl.signal);
      if (gen !== this.gen || ctrl.signal.aborted) return;
      this.ctrl = null;
      if (next.status === 'idle') this.pages = next.pages;
      onResult(next);
    } catch {
      if (this.ctrl === ctrl) this.ctrl = null;
    }
  }
}
