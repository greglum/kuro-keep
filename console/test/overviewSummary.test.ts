import { test } from 'node:test';
import assert from 'node:assert/strict';
import { summarizeGateway } from '../src/management/overviewSummary.ts';
import type { ApiKey, GuardrailLock, GuardrailPolicy, ModelRoute, PromptSummary, UsageBreakdown } from '../src/lib/types.ts';

test('summarizeGateway counts active keys, enabled resources, active locks, and 30d totals', () => {
  const now = Date.parse('2026-11-28T00:00:00Z');
  const keys: ApiKey[] = [
    {
      id: 'k1',
      name: 'Active',
      key_prefix: 'kgk_aaaa1111',
      principal_id: 'u1',
      app_id: 'workbench',
      scopes: ['model.generate'],
      created_at: '2026-11-01T00:00:00Z',
      revoked_at: null,
      expires_at: '2026-12-01T00:00:00Z',
    },
    {
      id: 'k2',
      name: 'Expired',
      key_prefix: 'kgk_bbbb2222',
      principal_id: 'u1',
      app_id: 'workbench',
      scopes: ['model.generate'],
      created_at: '2026-11-01T00:00:00Z',
      revoked_at: null,
      expires_at: '2026-11-20T00:00:00Z',
    },
    {
      id: 'k3',
      name: 'Revoked',
      key_prefix: 'kgk_cccc3333',
      principal_id: 'u1',
      app_id: 'workbench',
      scopes: ['sql.query'],
      created_at: '2026-11-01T00:00:00Z',
      revoked_at: '2026-11-22T00:00:00Z',
      expires_at: null,
    },
  ];
  const routes: ModelRoute[] = [
    {
      id: 'chat-prod',
      display_name: 'Chat',
      app_id: null,
      strategy: 'failover',
      targets: [{ resource_id: 'm1', weight: 100 }],
      enabled: true,
      created_at: '',
      updated_at: '',
    },
    {
      id: 'chat-off',
      display_name: 'Disabled',
      app_id: null,
      strategy: 'weighted',
      targets: [{ resource_id: 'm1', weight: 100 }],
      enabled: false,
      created_at: '',
      updated_at: '',
    },
  ];
  const prompts: PromptSummary[] = [
    {
      id: 'p1',
      display_name: 'Prompt 1',
      description: '',
      app_id: null,
      tags: [],
      current_version: 1,
      enabled: true,
      variables: [],
      created_at: '',
      updated_at: '',
    },
    {
      id: 'p2',
      display_name: 'Prompt 2',
      description: '',
      app_id: null,
      tags: [],
      current_version: 1,
      enabled: false,
      variables: [],
      created_at: '',
      updated_at: '',
    },
  ];
  const policies: GuardrailPolicy[] = [
    {
      id: 'g1',
      display_name: 'PII',
      app_id: null,
      stage: 'input',
      action: 'redact',
      priority: 100,
      enabled: true,
      rules: [{ kind: 'pii', kinds: ['email'] }],
      created_at: '',
      updated_at: '',
    },
  ];
  const locks: GuardrailLock[] = [
    {
      id: 'l1',
      policy_id: 'g1',
      app_id: 'workbench',
      principal_id: 'u1',
      reason: 'Too many hits',
      locked_until: '2026-11-29T00:00:00Z',
      cleared_at: null,
      created_at: '',
    },
    {
      id: 'l2',
      policy_id: 'g1',
      app_id: 'workbench',
      principal_id: 'u2',
      reason: 'Cleared',
      locked_until: '2026-11-29T00:00:00Z',
      cleared_at: '2026-11-28T00:00:00Z',
      created_at: '',
    },
  ];
  const breakdown: UsageBreakdown = {
    window_days: 30,
    by_model: [
      { resource_id: 'm1', operation: 'model.generate', requests: 12, errors: 1, settled_tokens: 900, cost_micros: 1500 },
      { resource_id: 'db1', operation: 'sql.query', requests: 8, errors: 0, settled_tokens: 0, cost_micros: 0 },
    ],
    by_key: [],
    guardrail_hits: [
      { policy_id: 'g1', stage: 'input', action: 'redact', events: 3, matches: 4 },
      { policy_id: 'g2', stage: 'output', action: 'block', events: 2, matches: 2 },
    ],
  };

  assert.deepEqual(summarizeGateway({ keys, routes, prompts, policies, locks, breakdown }, now), {
    activeKeys: 1,
    totalKeys: 3,
    enabledRoutes: 1,
    totalRoutes: 2,
    enabledPrompts: 1,
    totalPrompts: 2,
    enabledGuardrails: 1,
    totalGuardrails: 1,
    activeLocks: 1,
    requests30d: 20,
    costMicros30d: 1500,
    guardrailEvents30d: 5,
  });
});
