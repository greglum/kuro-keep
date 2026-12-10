import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { requestAll } from './api.ts';
import { createActionRunner, loadFor, loadStarted, settle, type ActionState, type KeyedLoad, type Load } from './loadState.ts';

export type { ActionState, Load };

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

/** A user-started mutation: pending, then the result or the error, never both. Repeating while
 *  pending stays quiet so a busy button can keep focus; starting after reset() while an earlier run
 *  is still in flight surfaces a busy notice instead of silently dropping the confirm. */
export function useAction<A extends unknown[], T>(
  fn: (...args: A) => Promise<{ data: T; requestId: string }>,
  onSuccess?: (data: T) => void,
  onStaleSuccess?: (data: T) => void,
): [ActionState<T>, (...args: A) => Promise<void>, () => void] {
  const [state, setState] = useState<ActionState<T>>({ status: 'idle' });
  const fnRef = useRef(fn);
  const doneRef = useRef(onSuccess);
  const staleDoneRef = useRef(onStaleSuccess);
  useLayoutEffect(() => {
    fnRef.current = fn;
    doneRef.current = onSuccess;
    staleDoneRef.current = onStaleSuccess;
  });
  const [runner] = useState(() =>
    createActionRunner(
      () => fnRef.current,
      () => doneRef.current,
      setState,
      () => staleDoneRef.current,
    ),
  );
  useEffect(() => {
    runner.attach();
    return () => runner.dispose();
  }, [runner]);
  return [state, runner.run, runner.reset];
}
