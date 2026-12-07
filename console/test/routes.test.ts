import { test } from 'node:test';
import assert from 'node:assert/strict';
import { buildRouteBody, formatEwmaMs, healthBadge, healthLabel } from '../src/management/routeBody.ts';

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

test('buildRouteBody accepts lowest_latency and health pills name circuit state', () => {
  const res = buildRouteBody({
    id: 'chat-fast',
    display_name: 'Fastest healthy target',
    app_id: '',
    strategy: 'lowest_latency',
    targets: [{ resource_id: 'gpt-primary', weight: '10' }],
    enabled: true,
  });
  assert.equal(res.ok, true);
  if (res.ok) assert.equal(res.body['strategy'], 'lowest_latency');
  assert.equal(healthLabel('open'), 'Open');
  assert.equal(healthLabel('half_open'), 'Half-open');
  assert.equal(healthLabel('closed'), 'Closed');
  assert.equal(healthBadge('open'), 'badge badge-bad');
  assert.equal(healthBadge('half_open'), 'badge badge-off');
  assert.equal(healthBadge('closed'), 'badge badge-ok');
  assert.equal(formatEwmaMs(12.4), '12 ms');
  assert.equal(formatEwmaMs(null), null);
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
