import { test } from 'node:test';
import assert from 'node:assert/strict';
import { errorFrom, fieldName, kindOf } from '../src/lib/api.ts';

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
