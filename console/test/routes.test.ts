import { test } from 'node:test';
import assert from 'node:assert/strict';
import { buildRouteBody } from '../src/management/routeBody.ts';

test('buildRouteBody builds failover and weighted route payloads', () => {
  const res = buildRouteBody({
    id: 'chat-prod',
    display_name: 'Production Chat Failover',
    app_id: '  workbench  ',
    strategy: 'failover',
    targets: [
      { resource_id: 'gpt-primary', weight: '100' },
      { resource_id: 'claude-backup', weight: '50' },
    ],
    enabled: true,
  });
  assert.equal(res.ok, true);
  if (res.ok) {
    assert.deepEqual(res.body, {
      id: 'chat-prod',
      display_name: 'Production Chat Failover',
      app_id: 'workbench',
      strategy: 'failover',
      targets: [
        { resource_id: 'gpt-primary', weight: 100 },
        { resource_id: 'claude-backup', weight: 50 },
      ],
      enabled: true,
    });
  }

  const globalRes = buildRouteBody({
    id: 'chat-split',
    display_name: 'Global Weighted',
    app_id: '',
    strategy: 'weighted',
    targets: [{ resource_id: 'gpt-primary', weight: '' }],
    enabled: false,
  });
  assert.equal(globalRes.ok, true);
  if (globalRes.ok) {
    assert.equal(globalRes.body['app_id'], null);
    assert.deepEqual(globalRes.body['targets'], [{ resource_id: 'gpt-primary', weight: 100 }]);
  }
});

test('buildRouteBody rejects invalid ids, duplicate targets, and out-of-range weights', () => {
  const validBase = {
    id: 'chat-prod',
    display_name: 'Route',
    app_id: '',
    strategy: 'failover' as const,
    targets: [{ resource_id: 'm1', weight: '100' }],
    enabled: true,
  };
  assert.equal(buildRouteBody({ ...validBase, id: 'Bad ID' }).ok, false);
  assert.equal(buildRouteBody({ ...validBase, display_name: ' ' }).ok, false);
  assert.equal(buildRouteBody({ ...validBase, display_name: 'bad\nname' }).ok, false);
  assert.equal(buildRouteBody({ ...validBase, targets: [] }).ok, false);
  assert.equal(
    buildRouteBody({
      ...validBase,
      targets: [
        { resource_id: 'm1', weight: '50' },
        { resource_id: 'm1', weight: '50' },
      ],
    }).ok,
    false,
  );
  assert.equal(buildRouteBody({ ...validBase, targets: [{ resource_id: 'm1', weight: '0' }] }).ok, false);
  assert.equal(buildRouteBody({ ...validBase, targets: [{ resource_id: 'm1', weight: '10001' }] }).ok, false);
});
