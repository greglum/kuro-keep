/** The decisions behind useLoad and useAction (hooks.ts), kept free of Preact so `npm test` runs them. */
import { ApiError } from './api.ts';

export type Load<T> = { status: 'loading' } | { status: 'error'; error: ApiError } | { status: 'ok'; data: T; requestId: string };

export function asApiError(err: unknown): ApiError {
  if (err instanceof ApiError) return err;
  return new ApiError(0, 'unavailable', 'Something went wrong while reading the answer. Try again.', '');
}

/** A load together with the key it was made for. */
export type KeyedLoad<T> = { key: string; load: Load<T> };

/** What a view asking for `key` may see. A result stored for another key reads as loading, even on
 *  the render before the new load starts, so one key's rows never show under another. */
export function loadFor<T>(stored: KeyedLoad<T>, key: string): Load<T> {
  return stored.key === key ? stored.load : { status: 'loading' };
}

/** Where a load starts: a reload of the same key keeps the current data, so forms and notices on
 *  the page survive it; a new key, or a reload after an error, shows loading. */
export function loadStarted<T>(prev: Load<T>, sameKey: boolean): Load<T> {
  return sameKey && prev.status === 'ok' ? prev : { status: 'loading' };
}

/** Settle one load. An aborted load (its key changed, or the view went away) reports nothing, so
 *  a slow old answer never replaces a newer one. */
export function settle<T>(
  run: Promise<{ data: T; requestId: string }>,
  signal: AbortSignal,
  set: (state: Load<T>) => void,
): Promise<void> {
  return run.then(
    (r) => {
      if (!signal.aborted) set({ status: 'ok', data: r.data, requestId: r.requestId });
    },
    (err: unknown) => {
      if (!signal.aborted) set({ status: 'error', error: asApiError(err) });
    },
  );
}
