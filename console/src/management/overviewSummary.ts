/**
 * Pure helpers for the operator Overview: the gateway and governance card, and the allowance warning.
 */
import type { ApiKey, GuardrailLock, GuardrailPolicy, ModelRoute, PromptSummary, UsageBreakdown, UsageRow } from '../lib/types.ts';
import { exactDollars } from './accountingBody.ts';
import { apiKeyStatus } from './apiKeyBody.ts';

/** The `limit` Overview asks every admin list for. */
export const LIST_LIMIT = 200;

export interface GatewayOverviewInput {
  keys: ApiKey[];
  routes: ModelRoute[];
  prompts: PromptSummary[];
  policies: GuardrailPolicy[];
  locks: GuardrailLock[];
  breakdown: UsageBreakdown;
}

export interface GatewayOverviewSummary {
  activeKeys: number;
  totalKeys: number;
  enabledRoutes: number;
  totalRoutes: number;
  enabledPrompts: number;
  totalPrompts: number;
  enabledGuardrails: number;
  totalGuardrails: number;
  activeLocks: number;
  requests30d: number;
  costMicros30d: number;
  guardrailEvents30d: number;
  /** True when a list reached its 200-row request limit, so its counts may be lower bounds. */
  keysCapped: boolean;
  routesCapped: boolean;
  promptsCapped: boolean;
  guardrailsCapped: boolean;
  locksCapped: boolean;
  /** True when the hit table stopped at its 100-row cap. */
  guardrailHitsTruncated: boolean;
}

export function summarizeGateway(input: GatewayOverviewInput, nowMs: number = Date.now()): GatewayOverviewSummary {
  const activeKeys = input.keys.filter((k) => apiKeyStatus(k, nowMs) === 'Active').length;
  const enabledRoutes = input.routes.filter((r) => r.enabled).length;
  const enabledPrompts = input.prompts.filter((p) => p.enabled).length;
  const enabledGuardrails = input.policies.filter((g) => g.enabled).length;
  const activeLocks = input.locks.filter((l) => !l.cleared_at).length;

  let requests30d = 0;
  let costMicros30d = 0;
  const summary = input.breakdown.summary;
  if (summary) {
    requests30d = summary.requests;
    costMicros30d = summary.cost_micros;
  } else {
    for (const row of input.breakdown.by_model) {
      requests30d += row.requests;
      costMicros30d += row.cost_micros;
    }
  }

  let guardrailEvents30d = 0;
  for (const hit of input.breakdown.guardrail_hits) {
    guardrailEvents30d += hit.events;
  }

  return {
    activeKeys,
    totalKeys: input.keys.length,
    enabledRoutes,
    totalRoutes: input.routes.length,
    enabledPrompts,
    totalPrompts: input.prompts.length,
    enabledGuardrails,
    totalGuardrails: input.policies.length,
    activeLocks,
    requests30d,
    costMicros30d,
    guardrailEvents30d,
    keysCapped: input.keys.length >= LIST_LIMIT,
    routesCapped: input.routes.length >= LIST_LIMIT,
    promptsCapped: input.prompts.length >= LIST_LIMIT,
    guardrailsCapped: input.policies.length >= LIST_LIMIT,
    locksCapped: input.locks.length >= LIST_LIMIT,
    guardrailHitsTruncated: input.breakdown.guardrail_hits.length >= 100,
  };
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
