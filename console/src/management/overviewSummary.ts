/**
 * Pure aggregation helpers for the operator Overview gateway and governance card.
 */
import type { ApiKey, GuardrailLock, GuardrailPolicy, ModelRoute, PromptSummary, UsageBreakdown } from '../lib/types.ts';
import { apiKeyStatus } from './apiKeyBody.ts';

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
}

export function summarizeGateway(input: GatewayOverviewInput, nowMs: number = Date.now()): GatewayOverviewSummary {
  const activeKeys = input.keys.filter((k) => apiKeyStatus(k, nowMs) === 'Active').length;
  const enabledRoutes = input.routes.filter((r) => r.enabled).length;
  const enabledPrompts = input.prompts.filter((p) => p.enabled).length;
  const enabledGuardrails = input.policies.filter((g) => g.enabled).length;
  const activeLocks = input.locks.filter((l) => !l.cleared_at).length;

  let requests30d = 0;
  let costMicros30d = 0;
  for (const row of input.breakdown.by_model) {
    requests30d += row.requests;
    costMicros30d += row.cost_micros;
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
  };
}
