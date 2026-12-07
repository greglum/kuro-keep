import { test } from 'node:test';
import assert from 'node:assert/strict';
import { configure } from '../src/lib/api.ts';
import { allowanceWarning, gatewayOverviewRows, heldCostLabel, loadAdminOverview } from '../src/management/overviewSummary.ts';
import type { AdminOverviewResponse, UsageRow } from '../src/lib/types.ts';

test('gateway overview uses one aggregate with exact totals beyond the old list limits', async (t) => {
  const server: AdminOverviewResponse = {
    unresolved: { count: 0, held_cost_micros: 0, held_tokens: 0 },
    guardrails: { enabled_policies: 2, total_policies: 3, active_locks: 1 },
    gateway: { active_keys: 203, total_keys: 357, enabled_routes: 12, total_routes: 14, enabled_prompts: 18, total_prompts: 26 },
    apps: { total: 2, enabled: 1, with_active_release: 1, budget_warning_count: 0, budget_warnings: [] },
    traffic_30d: { requests: 900, errors: 3, settled_tokens: 120, cost_micros: 2_000_000, guardrail_hits: 425 },
  };
  const calls: string[] = [];
  t.mock.method(globalThis, 'fetch', async (url: string) => {
    calls.push(url);
    return Response.json(server);
  });
  configure({ mode: 'management', apiBase: '/api/v1', basePath: '/', managementOrigin: '', managementBasePath: '/', workbench: null });
  const { data } = await loadAdminOverview(new AbortController().signal);
  assert.deepEqual(calls, ['/api/v1/admin/overview']);
  const rows = Object.fromEntries(gatewayOverviewRows(data).map((row) => [row.id, row.detail]));
  assert.deepEqual(rows, {
    keys: '203 active of 357',
    routing: '12 enabled of 14',
    prompts: '18 enabled of 26',
    guardrails: '2 enabled of 3 · 1 active lockout',
    usage: '900 requests · 3 errors · 120 settled tokens · $2.00 charged · 425 guardrail hits',
  });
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
