import { test } from 'node:test';
import assert from 'node:assert/strict';
import { ApiError, configure, errorFrom, fieldName, kindOf, request, requestAll, setCsrfToken } from '../src/lib/api.ts';

test('kindOf reads the error code first, then the status', () => {
  const cases: [number, string, string][] = [
    [422, 'unauthenticated', 'unauthenticated'],
    [401, '', 'unauthenticated'],
    [403, 'csrf_failed', 'denied'],
    [400, 'app_context_mismatch', 'denied'],
    [400, 'validation_failed', 'validation'],
    [400, 'key_expired', 'validation'],
    [422, '', 'validation'],
    [400, 'idempotency_conflict', 'conflict'],
    [409, '', 'conflict'],
    [400, 'allowance_exhausted', 'budget'],
    [429, '', 'budget'],
    [404, '', 'not_found'],
    [500, 'internal', 'unavailable'],
    [0, 'unavailable', 'unavailable'],
  ];
  for (const [status, code, kind] of cases) assert.equal(kindOf(status, code), kind, `${status} ${code}`);
});

test('fieldName takes a JSON pointer or a bare name', () => {
  assert.equal(fieldName('/id'), 'id');
  assert.equal(fieldName('id'), 'id');
  assert.equal(fieldName('/params/a~1b~0c'), 'a/b~c');
  assert.equal(fieldName(''), '');
});

test('errorFrom keeps the envelope field and fix, and falls back without JSON', async () => {
  const body = {
    error: {
      code: 'conflict',
      message: 'A connection with ID x already exists.',
      request_id: 'r1',
      field: '/id',
      fix: 'Pick another ID.',
    },
  };
  const e = await errorFrom(new Response(JSON.stringify(body), { status: 409, headers: { 'content-type': 'application/json' } }));
  assert.deepEqual(
    [e.kind, e.message, e.requestId, e.field, e.fix],
    ['conflict', body.error.message, 'r1', '/id', 'Pick another ID.'],
  );
  const bare = await errorFrom(new Response('oops', { status: 502, headers: { 'x-mw-request-id': 'r2' } }));
  assert.deepEqual([bare.kind, bare.code, bare.field, bare.requestId], ['unavailable', '', '', 'r2']);
});

test('errorFrom gives bare 408 and 413 responses clear user-facing messages', async () => {
  const timeout = await errorFrom(new Response('request timeout', { status: 408, headers: { 'x-mw-request-id': 'r3' } }));
  assert.deepEqual(
    [timeout.status, timeout.code, timeout.requestId, timeout.message],
    [408, '', 'r3', 'The request timed out before the server answered.'],
  );

  const tooLarge = await errorFrom(new Response('payload too large', { status: 413, headers: { 'x-mw-request-id': 'r4' } }));
  assert.deepEqual(
    [tooLarge.status, tooLarge.code, tooLarge.requestId, tooLarge.message],
    [413, '', 'r4', 'The request body is larger than the server allows.'],
  );
});

// request() is behind every console mutation: a stale CSRF token is refreshed once, then the
// mutation is retried once with the new token, and a second refusal is final.
const csrfFailure = () => Response.json({ error: { code: 'csrf_failed' } }, { status: 403 });
for (const scenario of [
  { name: 'stale token recovers', retry: () => Response.json({ id: 'a' }), calls: 3 },
  { name: 'second refusal is final', retry: csrfFailure, calls: 3, rejects: true },
  { name: 'failed refresh is final', refresh: () => new Response(null, { status: 401 }), calls: 2, rejects: true },
]) {
  test(`request csrf retry: ${scenario.name}`, async (t) => {
    const calls: { url: string; token: string | null }[] = [];
    t.mock.method(globalThis, 'fetch', async (url: string, options: RequestInit = {}) => {
      calls.push({ url, token: new Headers(options.headers).get('x-csrf-token') });
      // Every answer resolves at once, so an unbounded retry would spin on microtasks where no
      // test timeout can fire. Fail it fast instead.
      if (calls.length > 6) throw new Error('request() kept retrying');
      if (url === '/api/v1/me') return (scenario.refresh ?? (() => Response.json({ csrf_token: 'fresh' })))();
      return calls.length === 1 ? csrfFailure() : scenario.retry!();
    });
    configure({ mode: 'management', apiBase: '/api/v1', basePath: '/', managementOrigin: '', managementBasePath: '/', workbench: null });
    setCsrfToken('stale');
    const run = request('/admin/apps', { method: 'POST', body: {} });
    if (scenario.rejects) await assert.rejects(run, (e: unknown) => e instanceof ApiError && e.code === 'csrf_failed');
    else assert.deepEqual((await run).data, { id: 'a' });
    assert.equal(calls.length, scenario.calls);
    assert.deepEqual(calls[0], { url: '/api/v1/admin/apps', token: 'stale' });
    assert.equal(calls[1]?.url, '/api/v1/me');
    if (calls[2]) assert.deepEqual(calls[2], { url: '/api/v1/admin/apps', token: 'fresh' });
  });
}

test('requestAll follows continuation cursors and flags truncation at MAX_PAGES', async (t) => {
  configure({ mode: 'management', apiBase: '/api/v1', basePath: '/', managementOrigin: '', managementBasePath: '/', workbench: null });
  const urls: string[] = [];
  t.mock.method(globalThis, 'fetch', async (url: string) => {
    urls.push(url);
    if (url === '/api/v1/admin/groups?limit=200') {
      return Response.json({ items: [{ id: 'g-001' }], next_cursor: 'g-200' });
    }
    if (url === '/api/v1/admin/groups?limit=200&cursor=g-200') {
      return Response.json({ items: [{ id: 'g-201' }], next_cursor: null });
    }
    const n = urls.length;
    return Response.json({ items: [{ id: `m-${n}` }], next_cursor: `c-${n}` });
  });

  const full = await requestAll<{ id: string }>('/admin/groups');
  assert.deepEqual(full.data, { items: [{ id: 'g-001' }, { id: 'g-201' }], truncated: false });
  assert.deepEqual(urls, ['/api/v1/admin/groups?limit=200', '/api/v1/admin/groups?limit=200&cursor=g-200']);

  urls.length = 0;
  const capped = await requestAll<{ id: string }>('/admin/groups/g-201/members');
  assert.equal(capped.data.truncated, true);
  assert.equal(capped.data.items.length, 50);
  assert.equal(urls.length, 50);
});
