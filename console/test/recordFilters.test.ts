import test from 'node:test';
import assert from 'node:assert/strict';
import {
  auditTargetPreset,
  buildAuditExportBody,
  buildAuditQuery,
  buildRequestsExportBody,
  buildRequestsQuery,
  EMPTY_AUDIT_FILTERS,
  EMPTY_REQUEST_FILTERS,
  hasAuditFilters,
  hasRequestFilters,
  recordsLoaderKey,
} from '../src/management/recordFilters.ts';

test('request filters keep table query and CSV export payloads in sync and omit blanks', () => {
  assert.equal(hasRequestFilters(EMPTY_REQUEST_FILTERS), false);
  assert.deepEqual(buildRequestsQuery(EMPTY_REQUEST_FILTERS, undefined, 50), {
    limit: 50,
    cursor: undefined,
    app: undefined,
    resource: undefined,
    outcome: undefined,
  });
  assert.deepEqual(buildRequestsExportBody(EMPTY_REQUEST_FILTERS, 30, 5000), { days: 30, limit: 5000 });

  const filtered = { app: 'demo-app', resource: 'chat-model', outcome: 'upstream_failed' };
  assert.equal(hasRequestFilters(filtered), true);
  assert.deepEqual(buildRequestsQuery(filtered, 'cur-1', 50), {
    limit: 50,
    cursor: 'cur-1',
    app: 'demo-app',
    resource: 'chat-model',
    outcome: 'upstream_failed',
  });
  assert.deepEqual(buildRequestsExportBody(filtered, 7, 5000), {
    days: 7,
    limit: 5000,
    app: 'demo-app',
    resource: 'chat-model',
    outcome: 'upstream_failed',
  });
});

test('audit filters trim action, omit blanks, and generate distinct loader keys', () => {
  assert.equal(hasAuditFilters(EMPTY_AUDIT_FILTERS), false);
  const f = {
    outcome: 'refused',
    targetKind: 'app',
    targetId: ' example-app ',
    actor: '00000000-0000-4000-8000-000000000001',
    action: '  grant.create  ',
  };
  assert.equal(hasAuditFilters(f), true);
  const q = buildAuditQuery(f, undefined, 50);
  assert.deepEqual(q, {
    limit: 50,
    cursor: undefined,
    outcome: 'refused',
    target_kind: 'app',
    target_id: 'example-app',
    actor: '00000000-0000-4000-8000-000000000001',
    action: 'grant.create',
  });
  assert.deepEqual(buildAuditExportBody(f, 90, 5000), {
    days: 90,
    limit: 5000,
    outcome: 'refused',
    target_kind: 'app',
    target_id: 'example-app',
    actor: '00000000-0000-4000-8000-000000000001',
    action: 'grant.create',
  });
  const idOnly = { ...EMPTY_AUDIT_FILTERS, targetId: 'example-app' };
  assert.equal(hasAuditFilters(idOnly), false);
  assert.equal(buildAuditQuery(idOnly, undefined, 50).target_id, undefined);
  assert.deepEqual(buildAuditExportBody(idOnly, 30, 5000), { days: 30, limit: 5000 });

  const k1 = recordsLoaderKey('/admin/audit', buildAuditQuery({ ...EMPTY_AUDIT_FILTERS, action: 'a:b' }, undefined, 50));
  const k2 = recordsLoaderKey('/admin/audit', buildAuditQuery({ ...EMPTY_AUDIT_FILTERS, action: 'a' }, 'b', 50));
  assert.notEqual(k1, k2);
});

test('audit presets require both a supported target kind and an ID', () => {
  assert.deepEqual(auditTargetPreset([]), { targetKind: '', targetId: '' });
  assert.deepEqual(auditTargetPreset(['guardrail_policy', 'example']), {
    targetKind: 'guardrail_policy',
    targetId: 'example',
  });
  assert.equal(auditTargetPreset(['guardrail_policy']), null);
  assert.equal(auditTargetPreset(['unknown', 'example']), null);
  assert.equal(auditTargetPreset(['paid_operation', 'example', 'extra']), null);
});
