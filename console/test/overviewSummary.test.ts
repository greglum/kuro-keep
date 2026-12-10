import { test } from 'node:test';
import assert from 'node:assert/strict';
import { ApiError, configure } from '../src/lib/api.ts';
import {
  allowanceWarning,
  gatewayOverviewRows,
  heldCostLabel,
  loadAdminOverview,
  loadFleet,
  releaseLoadFailureError,
} from '../src/management/overviewSummary.ts';
import type { AdminOverviewResponse, App, Release, Resource, UsageRow } from '../src/lib/types.ts';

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

test('loadFleet records per-app release failures instead of coercing them to null', async (t) => {
  const apps: App[] = [
    { id: 'healthy', display_name: 'Healthy App', enabled: true, asset_visibility: 'public', active_release: 'v1', release_version: 1 },
    { id: 'broken', display_name: 'Broken App', enabled: true, asset_visibility: 'public', active_release: 'v1', release_version: 1 },
  ];
  const healthyRel: Release = { upload_id: 'u1', release: 'v2', state: 'validated', created_at: 100 };
  const resources: Resource[] = [];

  t.mock.method(globalThis, 'fetch', async (url: string) => {
    if (url.startsWith('/api/v1/admin/apps?')) return Response.json({ items: apps, next_cursor: null });
    if (url.startsWith('/api/v1/admin/resources?')) return Response.json({ items: resources, next_cursor: null });
    if (url.startsWith('/api/v1/admin/apps/healthy/releases?')) {
      return Response.json({ items: [healthyRel], active_release: 'v1', release_version: 1, next_cursor: null });
    }
    if (url.startsWith('/api/v1/admin/apps/broken/releases?')) {
      return Response.json(
        { error: { code: 'internal', message: 'Release storage check timed out.', request_id: 'req-rel-500' } },
        { status: 500, headers: { 'content-type': 'application/json' } },
      );
    }
    throw new Error(`unexpected URL: ${url}`);
  });
  configure({ mode: 'management', apiBase: '/api/v1', basePath: '/', managementOrigin: '', managementBasePath: '/', workbench: null });

  const result = await loadFleet(new AbortController().signal);
  assert.equal(result.data.apps.length, 2);
  assert.equal(result.data.releases.get('healthy')?.items.length, 1);
  assert.equal(result.data.releases.has('broken'), false);
  assert.equal(result.data.releaseFailures.length, 1);
  const failure = result.data.releaseFailures[0];
  assert.ok(failure);
  assert.equal(failure.app.id, 'broken');
  assert.equal(failure.error.status, 500);
  assert.equal(failure.error.requestId, 'req-rel-500');

  const wrapped = releaseLoadFailureError(result.data.releaseFailures);
  assert.ok(wrapped);
  assert.equal(wrapped.status, 500);
  assert.equal(wrapped.code, 'internal');
  assert.equal(wrapped.requestId, 'req-rel-500');
  assert.equal(wrapped.message, 'Could not check releases for Broken App. (Release storage check timed out.)');
});

test('releaseLoadFailureError coalesces many app failures and prioritizes unauthenticated errors', () => {
  assert.equal(releaseLoadFailureError([]), null);

  const mkApp = (id: string, display_name: string): App => ({
    id,
    display_name,
    enabled: true,
    asset_visibility: 'public',
    active_release: null,
    release_version: 0,
  });
  const serverErr = new ApiError(503, 'unavailable', 'Database busy.', 'r503');
  const authErr = new ApiError(401, 'unauthenticated', 'Session expired.', 'r401');

  const combined = releaseLoadFailureError([
    { app: mkApp('a1', 'App 1'), error: serverErr },
    { app: mkApp('a2', 'App 2'), error: serverErr },
    { app: mkApp('a3', 'App 3'), error: authErr },
    { app: mkApp('a4', 'App 4'), error: serverErr },
    { app: mkApp('a5', 'App 5'), error: serverErr },
  ]);
  assert.ok(combined);
  assert.equal(combined.kind, 'unauthenticated');
  assert.equal(combined.requestId, 'r401');
  assert.equal(combined.message, 'Could not check releases for App 1, App 2, App 3, and 2 more apps. (Session expired.)');
});

test('loadFleet propagates AbortError instead of recording an aborted read as a release failure', async (t) => {
  const apps: App[] = [
    { id: 'app-a', display_name: 'App A', enabled: true, asset_visibility: 'public', active_release: null, release_version: 0 },
  ];
  const ctrl = new AbortController();
  t.mock.method(globalThis, 'fetch', async (url: string) => {
    if (url.startsWith('/api/v1/admin/apps?')) return Response.json({ items: apps, next_cursor: null });
    if (url.startsWith('/api/v1/admin/resources?')) return Response.json({ items: [], next_cursor: null });
    if (url.startsWith('/api/v1/admin/apps/app-a/releases?')) {
      ctrl.abort();
      throw new DOMException('Aborted', 'AbortError');
    }
    throw new Error(`unexpected URL: ${url}`);
  });
  configure({ mode: 'management', apiBase: '/api/v1', basePath: '/', managementOrigin: '', managementBasePath: '/', workbench: null });

  await assert.rejects(loadFleet(ctrl.signal), (err: unknown) => err instanceof DOMException && err.name === 'AbortError');
});
