import test from 'node:test';
import assert from 'node:assert/strict';
import type { ModelRoute, Resource } from '../src/lib/types.ts';
import type { McpUpstream } from '../src/management/mcpUpstreamBody.ts';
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
  REQUEST_OUTCOMES,
  requestOutcomeTone,
  requestResourceOptions,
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

test('MCP and unknown resource filters preserve their values in the table query and CSV export', () => {
  for (const resource of ['mcp:example', '_unknown']) {
    const filters = { ...EMPTY_REQUEST_FILTERS, resource };
    assert.equal(hasRequestFilters(filters), true);
    assert.equal(buildRequestsQuery(filters, undefined, 50).resource, resource);
    assert.deepEqual(buildRequestsExportBody(filters, 30, 5000), { days: 30, limit: 5000, resource });
  }
});

test('resource options deduplicate resources, model routes, and MCP upstreams in order and append unknown', () => {
  const resource: Resource = {
    id: 'example',
    kind: 'model',
    display_name: 'Model',
    enabled: true,
    current_revision: 1,
    capabilities: [],
  };
  const route: ModelRoute = {
    id: 'route',
    display_name: 'Model route',
    app_id: null,
    strategy: 'failover',
    targets: [{ resource_id: resource.id, weight: 1 }],
    enabled: true,
    created_at: '2026-12-06T00:00:00Z',
    updated_at: '2026-12-06T00:00:00Z',
  };
  const upstream: McpUpstream = {
    id: 'example',
    display_name: 'Tools',
    endpoint_url: 'https://example.test',
    auth: { kind: 'none', secret: null },
    allow_private_network: false,
    enabled: false,
    updated_at: '2026-12-06T00:00:00Z',
  };
  assert.deepEqual(
    requestResourceOptions(
      [resource, { ...resource, id: 'another' }, resource],
      [upstream, upstream],
      [{ ...route, id: resource.id }, route],
    ),
    [
      { value: 'example', label: 'example' },
      { value: 'another', label: 'another' },
      { value: 'route', label: 'route' },
      { value: 'mcp:example', label: 'mcp:example' },
      { value: '_unknown', label: 'Unknown resource (_unknown)' },
    ],
  );
});

test('request outcome filters include the new outcomes and badges distinguish neutral outcomes from errors', () => {
  for (const outcome of ['content_filter', 'duplicate', 'pre_dispatch_revoked', 'tool_error', 'unsupported_content'] as const) {
    assert.ok(REQUEST_OUTCOMES.includes(outcome), outcome);
  }
  assert.equal(requestOutcomeTone('ok'), 'ok');
  for (const outcome of [
    'started',
    'duplicate',
    'client_disconnect',
    'slow_client',
    'pre_dispatch_revoked',
    'content_filter',
    'unsupported_content',
    'forbidden',
    'unauthenticated',
    'validation_failed',
    'not_found',
    'allowance_exhausted',
    'conflict',
    'csrf_failed',
    'unsupported_option',
    'unsupported_capability',
    'key_expired',
    'idempotency_conflict',
  ]) {
    assert.equal(requestOutcomeTone(outcome), 'neutral', outcome);
  }
  for (const outcome of ['tool_error', 'upstream_failed', 'unavailable', 'internal', 'future_outcome']) {
    assert.equal(requestOutcomeTone(outcome), 'bad', outcome);
  }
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
  assert.deepEqual(auditTargetPreset(['mcp_upstream', 'example']), {
    targetKind: 'mcp_upstream',
    targetId: 'example',
  });
  assert.deepEqual(auditTargetPreset(['mcp_upstream_tool', 'example/tool']), {
    targetKind: 'mcp_upstream_tool',
    targetId: 'example/tool',
  });
  assert.deepEqual(auditTargetPreset(['operator_token', 'tok-1']), {
    targetKind: 'operator_token',
    targetId: 'tok-1',
  });
  for (const key of ['__proto__', 'constructor', 'toString', 'valueOf', 'hasOwnProperty']) {
    assert.equal(auditTargetPreset([key, 'example']), null, key);
    assert.equal(requestOutcomeTone(key), 'bad', key);
  }
  assert.equal(auditTargetPreset(['guardrail_policy']), null);
  assert.equal(auditTargetPreset(['unknown', 'example']), null);
  assert.equal(auditTargetPreset(['paid_operation', 'example', 'extra']), null);
});
