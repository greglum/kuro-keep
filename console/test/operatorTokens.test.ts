import { test } from 'node:test';
import assert from 'node:assert/strict';
import { buildOperatorTokenBody, operatorTokenStatus } from '../src/management/operatorTokenBody.ts';

test('buildOperatorTokenBody validates name, scopes, and TTL bounds', () => {
  const ok = buildOperatorTokenBody({
    name: '  Laptop CLI  ',
    scopes: ['admin.ops', 'admin.read'],
    ttlHours: 8,
  });
  assert.equal(ok.ok, true);
  if (ok.ok) {
    assert.deepEqual(ok.body, {
      name: 'Laptop CLI',
      scopes: ['admin.read', 'admin.ops'],
      ttl_hours: 8,
    });
  }

  assert.equal(buildOperatorTokenBody({ name: '   ', scopes: ['admin.read'], ttlHours: 8 }).ok, false);
  assert.equal(buildOperatorTokenBody({ name: 'bad\nname', scopes: ['admin.read'], ttlHours: 8 }).ok, false);
  assert.equal(buildOperatorTokenBody({ name: 'ok', scopes: [], ttlHours: 8 }).ok, false);
  assert.equal(buildOperatorTokenBody({ name: 'ok', scopes: ['admin.read'], ttlHours: 0 }).ok, false);
  assert.equal(buildOperatorTokenBody({ name: 'ok', scopes: ['admin.read'], ttlHours: 721 }).ok, false);
});

test('operatorTokenStatus distinguishes Active, Expired, and Revoked', () => {
  const now = Date.parse('2026-12-06T12:00:00Z');
  assert.equal(operatorTokenStatus({ revoked_at: null, expires_at: '2026-12-06T20:00:00Z' }, now), 'Active');
  assert.equal(operatorTokenStatus({ revoked_at: null, expires_at: '2026-12-06T11:59:59Z' }, now), 'Expired');
  assert.equal(
    operatorTokenStatus({ revoked_at: '2026-12-06T10:00:00Z', expires_at: '2026-12-06T20:00:00Z' }, now),
    'Revoked',
  );
});
