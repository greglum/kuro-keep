/** The decisions behind useLoad and useAction (hooks.ts), kept free of Preact so `npm test` runs them. */
import { ApiError } from './api.ts';

export type Load<T> = { status: 'loading' } | { status: 'error'; error: ApiError } | { status: 'ok'; data: T; requestId: string };

export function asApiError(err: unknown): ApiError {
  if (err instanceof ApiError) return err;
  return new ApiError(0, 'unavailable', 'Something went wrong while reading the answer. Try again.', '');
}

export const ACTION_BUSY_CODE = 'request_in_progress';

export function busyActionError(): ApiError {
  return new ApiError(0, ACTION_BUSY_CODE, 'The previous request has not finished yet, so this one was not sent.', '');
}

export type ActionState<T> =
  | { status: 'idle' }
  | { status: 'pending' }
  | { status: 'error'; error: ApiError }
  | { status: 'ok'; data: T; requestId: string };

/** Keep one action run in flight at a time, drop local state writes after unmount, and notify on completion. */
export function createActionRunner<A extends unknown[], T>(
  getFn: () => (...args: A) => Promise<{ data: T; requestId: string }>,
  getOnSuccess: () => ((data: T) => void) | undefined,
  setState: (state: ActionState<T>) => void,
  getOnStaleSuccess?: () => ((data: T) => void) | undefined,
) {
  let seq = 0;
  let active: number | null = null;
  let busyNoticeSeq: number | null = null;
  let disposed = false;

  const run = async (...args: A) => {
    if (disposed) return;
    if (active !== null) {
      // Only quiet-ignore a repeat trigger while this attempt's pending state is still shown; if
      // reset() cleared pending (e.g. a reopened dialog), warn instead of silently dropping it.
      if (active !== seq) {
        seq += 1;
        busyNoticeSeq = seq;
        setState({ status: 'error', error: busyActionError() });
      }
      return;
    }
    seq += 1;
    const mySeq = seq;
    active = mySeq;
    busyNoticeSeq = null;
    setState({ status: 'pending' });
    try {
      const r = await getFn()(...args);
      if (active === mySeq) active = null;
      if (seq === mySeq) {
        busyNoticeSeq = null;
        if (!disposed) setState({ status: 'ok', data: r.data, requestId: r.requestId });
        getOnSuccess()?.(r.data);
      } else {
        if (!disposed && busyNoticeSeq !== null && seq === busyNoticeSeq) {
          busyNoticeSeq = null;
          setState({ status: 'idle' });
        }
        getOnStaleSuccess?.()?.(r.data);
      }
    } catch (err) {
      if (active === mySeq) active = null;
      if (disposed) return;
      if (seq === mySeq) {
        busyNoticeSeq = null;
        setState({ status: 'error', error: asApiError(err) });
      } else if (busyNoticeSeq !== null && seq === busyNoticeSeq) {
        busyNoticeSeq = null;
        setState({ status: 'idle' });
      }
    }
  };

  const reset = () => {
    if (disposed) return;
    busyNoticeSeq = null;
    seq += 1;
    setState({ status: 'idle' });
  };

  const attach = () => {
    disposed = false;
  };

  const dispose = () => {
    disposed = true;
    busyNoticeSeq = null;
  };

  return { run, reset, attach, dispose };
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
