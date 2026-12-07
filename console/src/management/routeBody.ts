/**
 * Validation and request-body builder for model routing aliases.
 */
import type { RouteStrategy, RouteTarget, TargetHealth } from '../lib/types.ts';
import {
  hasControlChar,
  ID_RULE_TEXT,
  MAX_ROUTE_TARGETS,
  MAX_ROUTE_WEIGHT,
  parseBoundedInt,
  VALID_ID,
} from '../lib/validate.ts';

export interface TargetDraft {
  resource_id: string;
  weight: string;
}

export interface RouteDraft {
  id: string;
  display_name: string;
  app_id: string;
  strategy: RouteStrategy;
  targets: TargetDraft[];
  enabled: boolean;
}

export function healthLabel(state: TargetHealth['state'] | string): string {
  if (state === 'open') return 'Open';
  if (state === 'half_open') return 'Half-open';
  return 'Closed';
}

export function healthBadge(state: TargetHealth['state'] | string): string {
  if (state === 'open') return 'badge badge-bad';
  if (state === 'half_open') return 'badge badge-off';
  return 'badge badge-ok';
}

export function formatEwmaMs(ms: number | null | undefined): string | null {
  if (ms == null || !Number.isFinite(ms)) return null;
  return `${Math.round(ms)} ms`;
}

export function buildRouteBody(
  draft: RouteDraft,
): { ok: true; body: Record<string, unknown> } | { ok: false; error: string } {
  const id = draft.id.trim();
  if (!VALID_ID.test(id)) {
    return { ok: false, error: ID_RULE_TEXT };
  }
  const displayName = draft.display_name.trim();
  if (!displayName || displayName.length > 80 || hasControlChar(displayName)) {
    return { ok: false, error: 'Display name must be 1 to 80 characters with no control characters.' };
  }
  if (draft.targets.length === 0 || draft.targets.length > MAX_ROUTE_TARGETS) {
    return { ok: false, error: `Add 1 to ${MAX_ROUTE_TARGETS} model targets.` };
  }

  const seen = new Set<string>();
  const targets: RouteTarget[] = [];
  for (const row of draft.targets) {
    const resourceId = row.resource_id.trim();
    if (!VALID_ID.test(resourceId)) {
      return { ok: false, error: `Invalid target model ID: ${row.resource_id}` };
    }
    if (seen.has(resourceId)) {
      return { ok: false, error: `Duplicate target model: ${resourceId}` };
    }
    seen.add(resourceId);

    const wRaw = row.weight.trim();
    const weight = parseBoundedInt(wRaw === '' ? '100' : wRaw, `Weight for ${resourceId}`, 1, MAX_ROUTE_WEIGHT);
    if (typeof weight === 'string') return { ok: false, error: weight };
    targets.push({ resource_id: resourceId, weight });
  }

  return {
    ok: true,
    body: {
      id,
      display_name: displayName,
      app_id: draft.app_id.trim() || null,
      strategy: draft.strategy,
      targets,
      enabled: draft.enabled,
    },
  };
}
