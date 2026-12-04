import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { requestAll, type ApiError } from './api.ts';
import { asApiError, loadFor, loadStarted, settle, type KeyedLoad, type Load } from './loadState.ts';

export type { Load };

/** Load data once per `key`, with a reload. Aborts the previous load when the key changes. A reload
 *  of the same key keeps showing the current data until the new answer arrives, so forms and
 *  notices on the page survive it. */
export function useLoad<T>(
  key: string,
  fn: (signal: AbortSignal) => Promise<{ data: T; requestId: string }>,
): [Load<T>, () => void] {
  const [stored, setStored] = useState<KeyedLoad<T>>({ key, load: { status: 'loading' } });
  const [tick, setTick] = useState(0);
  const fnRef = useRef(fn);
  useLayoutEffect(() => {
    fnRef.current = fn;
  });
  useEffect(() => {
    const ctrl = new AbortController();
    setStored((s) => ({ key, load: loadStarted(s.load, s.key === key) }));
    void settle<T>(fnRef.current(ctrl.signal), ctrl.signal, (load) => setStored({ key, load }));
    return () => ctrl.abort();
  }, [key, tick]);
  const reload = useCallback(() => setTick((t) => t + 1), []);
  return [loadFor(stored, key), reload];
}

/** Load all pages of a list with the same cancellation and reload behavior as useLoad. */
export function useLoadAll<T>(key: string, path: string) {
  return useLoad(key, (signal) => requestAll<T>(path, { signal }));
}

export type ActionState<T> =
  | { status: 'idle' }
  | { status: 'pending' }
  | { status: 'error'; error: ApiError }
  | { status: 'ok'; data: T; requestId: string };

/** A user-started mutation: pending, then the result or the error, never both. A run started
 *  while one is pending is ignored, so a busy submit button can stay focusable (SubmitButton). */
export function useAction<A extends unknown[], T>(
  fn: (...args: A) => Promise<{ data: T; requestId: string }>,
  onSuccess?: (data: T) => void,
): [ActionState<T>, (...args: A) => Promise<void>, () => void] {
  const [state, setState] = useState<ActionState<T>>({ status: 'idle' });
  const fnRef = useRef(fn);
  const doneRef = useRef(onSuccess);
  const busyRef = useRef(false);
  useLayoutEffect(() => {
    fnRef.current = fn;
    doneRef.current = onSuccess;
  });
  const run = useCallback(async (...args: A) => {
    if (busyRef.current) return;
    busyRef.current = true;
    setState({ status: 'pending' });
    try {
      const r = await fnRef.current(...args);
      setState({ status: 'ok', data: r.data, requestId: r.requestId });
      doneRef.current?.(r.data);
    } catch (err) {
      setState({ status: 'error', error: asApiError(err) });
    } finally {
      busyRef.current = false;
    }
  }, []);
  const reset = useCallback(() => setState({ status: 'idle' }), []);
  return [state, run, reset];
}
