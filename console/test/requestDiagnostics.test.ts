import assert from 'node:assert/strict';
import { test } from 'node:test';
import { ApiError, configure } from '../src/lib/api.ts';
import { loadRequestDetail, requestDetailHref } from '../src/management/requestDiagnostics.ts';

test('a pasted or linked retry ID loads its diagnostic chain and surfaces lookup errors', async (t) => {
  const retry = '2f33d1a8-1122-4455-88aa-334455667788';
  const root = '2f33d1a8-1122-4455-88aa-000000000000';
  const signal = new AbortController().signal;
  configure({ mode: 'management', apiBase: '/api/v1', basePath: '/', managementOrigin: '', managementBasePath: '/', workbench: null });
  const fetch = t.mock.method(globalThis, 'fetch', async (url: string, options: RequestInit) => {
    assert.equal(options.signal, signal);
    return url.endsWith(retry)
      ? Response.json({ root_request_id: root, route_id: 'route-a', attempts: [{ id: root }, { id: retry }] })
      : Response.json({ error: { code: 'not_found' } }, { status: 404 });
  });
  assert.equal(requestDetailHref(` ${retry}\n`), `#/operations/requests/${retry}`);
  const { data } = await loadRequestDetail(retry, signal);
  assert.equal(data.root_request_id, root);
  assert.deepEqual(data.attempts.map((attempt) => attempt.id), [root, retry]);
  assert.equal(fetch.mock.calls[0]?.arguments[0], `/api/v1/admin/requests/${retry}`);
  await assert.rejects(loadRequestDetail(root, signal), (err) => err instanceof ApiError && err.kind === 'not_found');
  await assert.rejects(loadRequestDetail('.', signal), (err) => err instanceof ApiError && err.kind === 'validation');
  assert.equal(fetch.mock.calls.length, 2, 'a dot segment cannot fetch the request list');
});
