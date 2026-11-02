import { test } from 'node:test';
import assert from 'node:assert/strict';
import { ApiError } from '../src/lib/api.ts';
import { asApiError, loadStarted, settle, type Load } from '../src/lib/loadState.ts';

const ok: Load<number> = { status: 'ok', data: 1, requestId: 'r1' };
const failed: Load<number> = { status: 'error', error: new ApiError(503, 'unavailable', 'Down.', '') };

test('a reload of the same key keeps the current data; anything else shows loading', () => {
  assert.equal(loadStarted(ok, true), ok);
  assert.deepEqual(loadStarted(ok, false), { status: 'loading' }, 'a new key never shows the old data');
  assert.deepEqual(loadStarted(failed, true), { status: 'loading' }, 'a retry after an error shows loading');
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
  assert.deepEqual([last.error.kind, last.error.status], ['unavailable', 0]);
});

test('asApiError keeps an ApiError and wraps anything else', () => {
  const e = new ApiError(403, 'denied', 'No.', 'r1');
  assert.equal(asApiError(e), e);
  const wrapped = asApiError('boom');
  assert.ok(wrapped instanceof ApiError);
  // An unreadable answer is the service's fault: an alert with Try again, under its own code.
  assert.deepEqual([wrapped.kind, wrapped.code, wrapped.status], ['unavailable', 'unavailable', 0]);
});
