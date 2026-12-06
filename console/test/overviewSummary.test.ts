import { test } from 'node:test';
import assert from 'node:assert/strict';
import { allowanceWarning, heldCostLabel, summarizeGateway } from '../src/management/overviewSummary.ts';
import type { ApiKey, GuardrailLock, GuardrailPolicy, ModelRoute, PromptSummary, UsageBreakdown, UsageRow } from '../src/lib/types.ts';

test('summarizeGateway counts active keys, enabled resources, active locks, and 30d totals', () => {
  const now = Date.parse('2026-11-28T00:00:00Z');
  const keys: ApiKey[] = [
    {
      id: 'k1',
      name: 'Active',
      key_prefix: 'kkp_aaaa1111',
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
      key_prefix: 'kkp_bbbb2222',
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
      key_prefix: 'kkp_cccc3333',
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
    keysCapped: false,
    routesCapped: false,
    promptsCapped: false,
    guardrailsCapped: false,
    locksCapped: false,
    guardrailHitsTruncated: false,
  });

  const withSummary: UsageBreakdown = {
    ...breakdown,
    summary: {
      requests: 100,
      ok_requests: 90,
      errors: 10,
      settled_tokens: 5000,
      cost_micros: 9000,
      p50_ms: 12,
      p95_ms: 40,
    },
  };
  const summarized = summarizeGateway({ keys, routes, prompts, policies, locks, breakdown: withSummary }, now);
  assert.equal(summarized.requests30d, 100, 'summary overrides a smaller by_model sum');
  assert.equal(summarized.costMicros30d, 9000);
  assert.equal(summarized.guardrailHitsTruncated, false);

  const hits = Array.from({ length: 100 }, (_, i) => ({
    policy_id: `g${i}`,
    stage: 'input',
    action: 'redact',
    events: 1,
    matches: 1,
  }));
  const truncated = summarizeGateway(
    { keys, routes, prompts, policies, locks, breakdown: { ...breakdown, guardrail_hits: hits } },
    now,
  );
  assert.equal(truncated.guardrailHitsTruncated, true);
  assert.equal(truncated.guardrailEvents30d, 100);
});

test('summarizeGateway flags each list that reached its 200-row request limit', () => {
  const many = <T>(n: number, item: T): T[] => Array.from({ length: n }, () => item);
  const breakdown: UsageBreakdown = { window_days: 30, by_model: [], by_key: [], guardrail_hits: [] };
  const key = { id: 'k', name: 'k', key_prefix: 'kkp_aaaa1111', principal_id: 'u1', app_id: 'a', scopes: [], created_at: '', revoked_at: null, expires_at: null } as ApiKey;
  const route = { id: 'r', enabled: true } as ModelRoute;
  const prompt = { id: 'p', enabled: true } as PromptSummary;
  const policy = { id: 'g', enabled: true } as GuardrailPolicy;
  const lock = { id: 'l', cleared_at: null } as GuardrailLock;
  const at = (n: number) =>
    summarizeGateway({
      keys: many(n, key),
      routes: many(n, route),
      prompts: many(n, prompt),
      policies: many(n, policy),
      locks: many(n, lock),
      breakdown,
    });

  const full = at(200);
  assert.deepEqual(
    [full.keysCapped, full.routesCapped, full.promptsCapped, full.guardrailsCapped, full.locksCapped],
    [true, true, true, true, true],
  );
  const under = at(199);
  assert.deepEqual(
    [under.keysCapped, under.routesCapped, under.promptsCapped, under.guardrailsCapped, under.locksCapped],
    [false, false, false, false, false],
  );
});

test('heldCostLabel names a safe hold and refuses an unsafe one', () => {
  assert.equal(heldCostLabel(0), '');
  assert.equal(heldCostLabel(-1), '');
  assert.equal(heldCostLabel(3_500), '$0.0035 held');
  assert.equal(heldCostLabel(5_000_000), '$5.00 held');
  assert.equal(heldCostLabel(Number.MAX_SAFE_INTEGER + 1), 'held amount too large to display');
});

test('allowanceWarning counts held cost as admission does and names it only when it explains the share', () => {
  const row = (patch: Partial<UsageRow>): UsageRow => ({
    app_id: 'workbench',
    period: '2026-12-01',
    token_limit: 1_000,
    cost_limit_micros: 5_000_000,
    max_concurrent: 4,
    settled_tokens: 0,
    settled_cost_micros: 0,
    open_tokens: 0,
    unresolved_tokens: 0,
    unresolved_count: 0,
    held_cost_micros: 0,
    ...patch,
  });
  // A fixed-price search holds the whole limit: no tokens and nothing settled, yet the next call is refused.
  assert.deepEqual(allowanceWarning(row({ held_cost_micros: 5_000_000 })), {
    percent: 100,
    held: '$5.00 held for calls with no final charge yet',
  });
  assert.equal(allowanceWarning(row({ settled_cost_micros: 1_000_000, held_cost_micros: 3_000_000 }))?.percent, 80);
  assert.equal(allowanceWarning(row({ settled_cost_micros: 1_000_000, held_cost_micros: 2_999_999 })), null);
  assert.deepEqual(allowanceWarning(row({ settled_cost_micros: 5_000_000 })), { percent: 100, held: '' });
  assert.deepEqual(
    allowanceWarning(row({ settled_tokens: 900, held_cost_micros: 1 })),
    { percent: 90, held: '' },
    'the token share is larger, so the held cost does not explain it',
  );
  assert.equal(allowanceWarning(row({ cost_limit_micros: null, held_cost_micros: 5_000_000 })), null, 'no cost limit');
  // A limit lowered to zero while a call is outstanding still names the hold. Zero use needs no warning.
  assert.deepEqual(allowanceWarning(row({ cost_limit_micros: 0, held_cost_micros: 3_500 })), {
    percent: 100,
    held: '$0.0035 held for calls with no final charge yet',
  });
  assert.equal(allowanceWarning(row({ cost_limit_micros: 0 })), null);
  // Past the safe integer range the warning still shows, without an amount JSON may have rounded.
  const large = Number.MAX_SAFE_INTEGER + 1;
  assert.deepEqual(allowanceWarning(row({ cost_limit_micros: large, held_cost_micros: large })), {
    percent: 100,
    held: 'a held amount that cannot be shown exactly',
  });
});
