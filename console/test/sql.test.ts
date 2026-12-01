import { test } from 'node:test';
import assert from 'node:assert/strict';
import { emptyOperation, emptyParam, paramsEmptyText } from '../src/management/sqlConfig.ts';
import { coerce, readParams, runSearch } from '../src/app/calls.ts';
import { configure } from '../src/lib/api.ts';
import { emptyText, factsText, formatCell } from '../src/lib/sqlResult.ts';

const op = (sql: string, params = 0) => ({
  ...emptyOperation(),
  name: 'by_region',
  sql,
  params: Array.from({ length: params }, (_, i) => ({ ...emptyParam(), name: `p${i}` })),
});

test('coerce turns form text into the declared parameter type', () => {
  const param = (type: 'text' | 'int' | 'bool' | 'date', required = true) => ({ name: 'n', type, required });
  assert.deepEqual(coerce(param('bool'), 'on'), { value: true });
  assert.deepEqual(coerce(param('bool'), null), { value: false });
  assert.deepEqual(coerce(param('text'), '  '), { error: 'n is required.' });
  assert.deepEqual(coerce(param('text', false), ''), { value: null });
  assert.deepEqual(coerce(param('int'), ' -42 '), { value: -42 });
  assert.deepEqual(coerce(param('int'), '4.2'), { error: 'n must be a whole number.' });
  assert.deepEqual(coerce(param('int'), '9007199254740993'), { error: 'n is too large.' });
  assert.deepEqual(coerce(param('date'), '2026-11-01'), { value: '2026-11-01' });
  assert.deepEqual(coerce(param('date'), '11/01/2026'), { error: 'n must be a date.' });
  assert.deepEqual(coerce(param('text'), ' west '), { value: 'west' });
});

test('readParams reads each parameter under its prefix and stops at the first error', () => {
  const params = [
    { name: 'region', type: 'text' as const, required: true },
    { name: 'limit', type: 'int' as const, required: false },
  ];
  const form = new FormData();
  form.set('dry-region', 'west');
  form.set('region', 'east');
  form.set('dry-limit', '5');
  assert.deepEqual(readParams(form, params, 'dry-'), { params: { region: 'west', limit: 5 } });
  form.set('dry-limit', 'x');
  assert.deepEqual(readParams(form, params, 'dry-'), { error: 'limit must be a whole number.' });
  assert.deepEqual(readParams(new FormData(), params, 'dry-'), { error: 'region is required.' });
});

test('paramsEmptyText shows the empty line only for an operation with no parameters', () => {
  assert.equal(paramsEmptyText([]), 'None. Add one for each placeholder.');
  assert.equal(paramsEmptyText([emptyParam()]), null);
});

test('runSearch maps search.query results and falls back to vector search only for a legacy grant', async (t) => {
  configure({ mode: 'app', apiBase: '/api', basePath: '/', managementOrigin: '', managementBasePath: '/', workbench: null });
  const json = (status: number, body: unknown) =>
    new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
  const urls: string[] = [];
  let queryStatus = 200;
  t.mock.method(globalThis, 'fetch', async (url: string) => {
    urls.push(url);
    if (url.endsWith('/vector/r/search')) return json(200, { matches: [], trace: {} });
    if (queryStatus !== 200) return json(queryStatus, { error: { code: 'unsupported_capability', message: 'no' } });
    const source = { document_id: 'd', title: 'T', uri: 'u', chunk: 2 };
    return json(200, { request_id: 'q1', results: [{ text: 't', source, score: 0.5, metadata: {} }], trace: {} });
  });
  const target = { resource: 'r', corpus: 'c', contract: 'search.query' as const };
  const r = await runSearch(target, 'q', 3);
  assert.deepEqual(r.data.matches, [{ document_id: 'd', title: 'T', source_ref: 'u', chunk: 2, text: 't', score: 0.5 }]);
  assert.equal(r.data.request_id, 'q1');
  queryStatus = 400;
  await assert.rejects(runSearch(target, 'q', 3), /no/);
  urls.length = 0;
  await runSearch({ ...target, legacy: true }, 'q', 3);
  assert.deepEqual(urls, ['/api/search/r/query', '/api/vector/r/search']);
  urls.length = 0;
  await runSearch({ ...target, contract: 'vector.search' }, 'q', 3);
  assert.deepEqual(urls, ['/api/vector/r/search']);
});

test('SQL results never present a rounded integer or partial facts as complete', () => {
  // As the Console receives them: both IDs parse to 9007199254740992.
  const [a, b, nested] = JSON.parse('[9007199254740993, 9007199254740992, {"id": 9007199254740993}]') as unknown[];
  for (const cell of [a, b, nested]) assert.doesNotMatch(formatCell(cell), /9007199254740992/);
  assert.equal(formatCell(Number.MAX_SAFE_INTEGER), '9007199254740991');
  assert.equal(formatCell(1e300), 'about 1.00000e+300 (too large to show exactly)');
  assert.equal(formatCell(-1e20), 'about -1.00000e+20 (too large to show exactly)');
  for (const jsonb of ['{"id":18446744073709555713}', '18446744073709555713'])
    assert.doesNotMatch(formatCell(JSON.parse(jsonb)), /1844674407370955/, 'JSONB has no integer limit');
  assert.equal(formatCell({ n: 1.5 }), '{"n":1.5}');

  const facts = (n: number, truncated = false) =>
    factsText('orders', { columns: ['id'], rows: Array.from({ length: n }, (_, i) => [i]), truncated });
  assert.equal(facts(2), 'Facts from orders:\nid\n0\n1');
  assert.doesNotMatch(facts(50), /partial/);
  for (const partial of [facts(51), facts(50, true), facts(0, true)]) assert.match(partial, /partial/);
  assert.notEqual(facts(0), facts(0, true));
  assert.doesNotMatch(facts(51), /\n50$/);
  assert.notEqual(emptyText(true), emptyText(false));
});
