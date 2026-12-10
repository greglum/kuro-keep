import { test } from 'node:test';
import assert from 'node:assert/strict';
import { ApiError } from '../src/lib/api.ts';
import {
  ACTION_BUSY_CODE,
  asApiError,
  createActionRunner,
  loadFor,
  loadStarted,
  settle,
  type ActionState,
  type Load,
} from '../src/lib/loadState.ts';

const ok: Load<number> = { status: 'ok', data: 1, requestId: 'r1' };
const failed: Load<number> = { status: 'error', error: new ApiError(503, 'unavailable', 'Down.', '') };

test('a reload of the same key keeps the current data; anything else shows loading', () => {
  assert.equal(loadStarted(ok, true), ok);
  assert.deepEqual(loadStarted(ok, false), { status: 'loading' }, 'a new key never shows the old data');
  assert.deepEqual(loadStarted(failed, true), { status: 'loading' }, 'a retry after an error shows loading');
});

test('a result stored for another key reads as loading, even before the new load starts', () => {
  assert.equal(loadFor({ key: 'a', load: ok }, 'a'), ok);
  assert.deepEqual(loadFor({ key: 'a', load: ok }, 'b'), { status: 'loading' });
  assert.deepEqual(loadFor({ key: 'a', load: failed }, 'b'), { status: 'loading' });
});

test('settle reports an answer or an error, and nothing once aborted', async () => {
  const seen: Load<number>[] = [];
  const set = (s: Load<number>) => seen.push(s);
  await settle(Promise.resolve({ data: 2, requestId: 'r2' }), new AbortController().signal, set);
  assert.deepEqual(seen, [{ status: 'ok', data: 2, requestId: 'r2' }]);

  const aborted = new AbortController();
  aborted.abort();
  await settle(Promise.resolve({ data: 3, requestId: 'r3' }), aborted.signal, set);
  await settle(Promise.reject(new Error('late')), aborted.signal, set);
  assert.equal(seen.length, 1, 'an aborted load never replaces a newer one');

  await settle(Promise.reject(new TypeError('bad json')), new AbortController().signal, set);
  const last = seen[1];
  assert.ok(last?.status === 'error');
  // An unreadable answer is the service's fault: an alert with Try again, under its own code.
  assert.deepEqual([last.error.kind, last.error.code, last.error.status], ['unavailable', 'unavailable', 0]);
});

test('asApiError keeps an ApiError as it is', () => {
  const e = new ApiError(403, 'denied', 'No.', 'r1');
  assert.equal(asApiError(e), e);
});

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

test('createActionRunner drops stale dialog callbacks after reset, auto-clears busy notices, and still triggers stale refresh', async () => {
  const states: ActionState<string>[] = [];
  const successes: string[] = [];
  const staleSuccesses: string[] = [];
  const calls: string[] = [];
  const gates = new Map<string, ReturnType<typeof deferred<{ data: string; requestId: string }>>>();

  const runner = createActionRunner(
    () => (id: string) => {
      calls.push(id);
      const d = deferred<{ data: string; requestId: string }>();
      gates.set(id, d);
      return d.promise;
    },
    () => (data: string) => successes.push(data),
    (s) => states.push(s),
    () => (data: string) => staleSuccesses.push(data),
  );

  const p1 = runner.run('grant-x');
  // Double click while pending stays quietly pending without issuing a second request.
  await runner.run('grant-x');
  assert.deepEqual(calls, ['grant-x']);
  assert.deepEqual(states, [{ status: 'pending' }]);

  // Operator closes Grant X dialog and opens Grant Y dialog, which calls reset() while X is in flight.
  runner.reset();
  assert.deepEqual(states.at(-1), { status: 'idle' });

  // Confirming Y while X is still in flight surfaces an explicit busy error instead of returning silently.
  await runner.run('grant-y');
  assert.deepEqual(calls, ['grant-x']);
  const busyState = states.at(-1);
  assert.equal(busyState?.status, 'error');
  assert.equal(busyState.error.code, ACTION_BUSY_CODE);

  // When X finally completes, onSuccess is suppressed (so Y's dialog stays open), stale refresh still fires,
  // and the stale busy notice automatically clears back to idle.
  gates.get('grant-x')?.resolve({ data: 'removed-x', requestId: 'r1' });
  await p1;
  assert.deepEqual(successes, []);
  assert.deepEqual(staleSuccesses, ['removed-x']);
  assert.deepEqual(states.at(-1), { status: 'idle' });

  // Now that X has settled, confirming Y runs and invokes onSuccess cleanly.
  const p2 = runner.run('grant-y');
  assert.deepEqual(calls, ['grant-x', 'grant-y']);
  gates.get('grant-y')?.resolve({ data: 'removed-y', requestId: 'r2' });
  await p2;
  assert.deepEqual(successes, ['removed-y']);
  assert.deepEqual(staleSuccesses, ['removed-x']);
  assert.deepEqual(states.at(-1), { status: 'ok', data: 'removed-y', requestId: 'r2' });

  // If an earlier run rejects while another dialog's busy notice is showing, clear to idle without surfacing X's error.
  const pFail = runner.run('grant-z');
  runner.reset();
  await runner.run('grant-w');
  assert.equal(states.at(-1)?.status, 'error');
  gates.get('grant-z')?.reject(new ApiError(500, 'internal', 'Failed.', 'r-z'));
  await pFail;
  assert.deepEqual(states.at(-1), { status: 'idle' });
  assert.deepEqual(staleSuccesses, ['removed-x']);
});

test('createActionRunner skips local state writes after unmount while preserving parent success notifications', async () => {
  const states: ActionState<string>[] = [];
  const calls: string[] = [];
  const successes: string[] = [];
  const gate1 = deferred<{ data: string; requestId: string }>();
  const gate2 = deferred<{ data: string; requestId: string }>();
  const gate3 = deferred<{ data: string; requestId: string }>();
  const gate4 = deferred<{ data: string; requestId: string }>();
  let followPromise: Promise<void> | null = null;

  const runner = createActionRunner(
    () => (id: string) => {
      calls.push(id);
      if (id === 'first') return gate1.promise;
      if (id === 'second') return gate2.promise;
      if (id === 'third') return gate3.promise;
      return gate4.promise;
    },
    () => (data: string) => {
      successes.push(data);
      if (data === 'third-ok') followPromise = runner.run('follow-up');
    },
    (s) => states.push(s),
  );

  const p1 = runner.run('first');
  runner.dispose();
  gate1.reject(new ApiError(500, 'internal', 'Late failure', 'r-late'));
  await p1;
  assert.deepEqual(states, [{ status: 'pending' }]);
  assert.deepEqual(successes, []);

  // Re-attaching enables another run; if unmounted mid-flight without reset(), a successful mutation
  // still notifies its mounted parent via onSuccess while skipping setState on the unmounted child.
  runner.attach();
  const p2 = runner.run('second');
  runner.dispose();
  gate2.resolve({ data: 'second-ok', requestId: 'r2' });
  await p2;
  assert.deepEqual(successes, ['second-ok']);
  assert.deepEqual(states, [{ status: 'pending' }, { status: 'pending' }]);

  // Re-attaching again enables new runs and re-entrant follow-ups from onSuccess after active clears.
  runner.attach();
  const p3 = runner.run('third');
  gate3.resolve({ data: 'third-ok', requestId: 'r3' });
  await p3;
  assert.ok(followPromise);
  gate4.resolve({ data: 'follow-up-ok', requestId: 'r4' });
  await followPromise;
  assert.deepEqual(calls, ['first', 'second', 'third', 'follow-up']);
  assert.deepEqual(states.at(-1), { status: 'ok', data: 'follow-up-ok', requestId: 'r4' });
});
