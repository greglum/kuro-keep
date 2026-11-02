import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { ApiError } from './api.ts';

export type Load<T> = { status: 'loading' } | { status: 'error'; error: ApiError } | { status: 'ok'; data: T; requestId: string };

function asApiError(err: unknown): ApiError {
  if (err instanceof ApiError) return err;
  return new ApiError(0, 'unavailable', 'Something went wrong while reading the answer. Try again.', '');
}

/** Load data once per `key`, with a reload. Aborts the previous load when the key changes. A reload
 *  of the same key keeps showing the current data until the new answer arrives, so forms and
 *  notices on the page survive it. */
export function useLoad<T>(
  key: string,
  fn: (signal: AbortSignal) => Promise<{ data: T; requestId: string }>,
): [Load<T>, () => void] {
  const [state, setState] = useState<Load<T>>({ status: 'loading' });
  const [tick, setTick] = useState(0);
  const fnRef = useRef(fn);
  const keyRef = useRef(key);
  useLayoutEffect(() => {
    fnRef.current = fn;
  });
  useEffect(() => {
    const ctrl = new AbortController();
    const sameKey = keyRef.current === key;
    keyRef.current = key;
    setState((s) => (sameKey && s.status === 'ok' ? s : { status: 'loading' }));
    fnRef.current(ctrl.signal).then(
      (r) => {
        if (!ctrl.signal.aborted) setState({ status: 'ok', data: r.data, requestId: r.requestId });
      },
      (err: unknown) => {
        if (!ctrl.signal.aborted) setState({ status: 'error', error: asApiError(err) });
      },
    );
    return () => ctrl.abort();
  }, [key, tick]);
  const reload = useCallback(() => setTick((t) => t + 1), []);
  return [state, reload];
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
