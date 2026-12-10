import { ApiError, request, requestAll } from '../lib/api.ts';
import { count, dollars } from '../lib/format.ts';
import { asApiError } from '../lib/loadState.ts';
import { href } from '../lib/router.ts';
import type { AdminOverviewResponse, App, Resource, UsageRow } from '../lib/types.ts';
import { exactDollars } from './accountingBody.ts';
import { loadReleases, type ReleaseList } from './releaseStatus.ts';

export interface ReleaseLoadFailure {
  app: App;
  error: ApiError;
}

export interface Fleet {
  apps: App[];
  releases: Map<string, ReleaseList>;
  releaseFailures: ReleaseLoadFailure[];
  resources: Resource[];
}

export async function loadFleet(signal: AbortSignal): Promise<{ data: Fleet; requestId: string }> {
  const [a, r] = await Promise.all([
    requestAll<App>('/admin/apps', { signal }),
    requestAll<Resource>('/admin/resources', { signal }),
  ]);
  const outcomes = await Promise.all(
    a.data.items.map((app) =>
      loadReleases(app.id, signal).then(
        (res) => ({ ok: true as const, app, list: res.data }),
        (err: unknown) => {
          if (signal.aborted) throw err;
          return { ok: false as const, app, error: asApiError(err) };
        },
      ),
    ),
  );
  const releases = new Map<string, ReleaseList>();
  const releaseFailures: ReleaseLoadFailure[] = [];
  for (const outcome of outcomes) {
    if (outcome.ok) releases.set(outcome.app.id, outcome.list);
    else releaseFailures.push({ app: outcome.app, error: outcome.error });
  }
  return {
    data: { apps: a.data.items, releases, releaseFailures, resources: r.data.items },
    requestId: a.requestId,
  };
}

const MAX_NAMED_FAILURES = 3;

export function releaseLoadFailureError(failures: readonly ReleaseLoadFailure[]): ApiError | null {
  const lead = failures.find((f) => f.error.kind === 'unauthenticated') ?? failures[0];
  if (!lead) return null;
  const shown = failures.slice(0, MAX_NAMED_FAILURES).map((f) => f.app.display_name || f.app.id);
  const extra = failures.length - shown.length;
  const subject =
    extra > 0 ? `${shown.join(', ')}, and ${extra} more ${extra === 1 ? 'app' : 'apps'}` : shown.join(', ');
  const detail = lead.error.message ? ` (${lead.error.message})` : '';
  return new ApiError(
    lead.error.status,
    lead.error.code,
    `Could not check releases for ${subject}.${detail}`,
    lead.error.requestId,
    { field: lead.error.field, fix: lead.error.fix },
  );
}

/** Maximum page size for usage and principal budgets. */
export const LIST_LIMIT = 200;

export function loadAdminOverview(signal: AbortSignal) {
  return request<AdminOverviewResponse>('/admin/overview', { signal });
}

export function gatewayOverviewRows({ gateway, guardrails, traffic_30d: traffic }: AdminOverviewResponse) {
  return [
    {
      id: 'keys',
      area: 'Virtual API keys',
      detail: `${count(gateway.active_keys)} active of ${count(gateway.total_keys)}`,
      to: href('access', 'keys'),
      linkLabel: 'Manage keys',
    },
    {
      id: 'routing',
      area: 'Model routing aliases',
      detail: `${count(gateway.enabled_routes)} enabled of ${count(gateway.total_routes)}`,
      to: href('resources', 'routing'),
      linkLabel: 'Configure routes',
    },
    {
      id: 'prompts',
      area: 'Prompt registry',
      detail: `${count(gateway.enabled_prompts)} enabled of ${count(gateway.total_prompts)}`,
      to: href('resources', 'prompts'),
      linkLabel: 'Manage prompts',
    },
    {
      id: 'guardrails',
      area: 'Guardrails and lockouts',
      detail: `${count(guardrails.enabled_policies)} enabled of ${count(guardrails.total_policies)} · ${count(guardrails.active_locks)} active ${guardrails.active_locks === 1 ? 'lockout' : 'lockouts'}`,
      to: href('operations', 'guardrails'),
      linkLabel: 'Inspect guardrails',
    },
    {
      id: 'usage',
      area: '30-day governed traffic',
      detail: `${count(traffic.requests)} requests · ${count(traffic.errors)} errors · ${count(traffic.settled_tokens)} settled tokens · ${dollars(traffic.cost_micros)} charged · ${count(traffic.guardrail_hits)} guardrail hits`,
      to: href('operations', 'usage'),
      linkLabel: 'Usage breakdown',
    },
  ];
}

/** Held cost beside a settled charge. Empty when nothing is held. */
export function heldCostLabel(heldCostMicros: number): string {
  if (heldCostMicros <= 0) return '';
  if (!Number.isSafeInteger(heldCostMicros)) return 'held amount too large to display';
  return `${exactDollars(heldCostMicros)} held`;
}

const NEAR = 0.8;

export const tokensUsed = (r: UsageRow) => r.settled_tokens + r.open_tokens + r.unresolved_tokens;

/** The part of `limit` used. No limit uses none of it, and any use of a zero limit uses all of it. */
const share = (used: number, limit: number | null) => {
  if (limit === null) return 0;
  if (limit === 0) return used > 0 ? 1 : 0;
  return used / limit;
};

export interface AllowanceWarning {
  percent: number;
  /** The held cost, in words, when it is part of the share shown. Empty otherwise. */
  held: string;
}

/**
 * An app near or past its allowance: the larger of its token and cost shares, or null below the
 * warning level or with no limit. Admission counts held cost with settled cost, so this does too.
 * An amount JSON may have rounded still warns, but is not shown as exact.
 */
export function allowanceWarning(r: UsageRow): AllowanceWarning | null {
  const tokens = share(tokensUsed(r), r.token_limit);
  const cost = share(r.settled_cost_micros + r.held_cost_micros, r.cost_limit_micros);
  const used = Math.max(tokens, cost);
  if (used < NEAR) return null;
  const amount = Number.isSafeInteger(r.held_cost_micros)
    ? `${exactDollars(r.held_cost_micros)} held for calls with no final charge yet`
    : 'a held amount that cannot be shown exactly';
  return {
    percent: Math.min(999, Math.round(used * 100)),
    held: r.held_cost_micros > 0 && cost >= tokens ? amount : '',
  };
}
