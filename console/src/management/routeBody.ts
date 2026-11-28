/**
 * Validation and request-body builder for model routing aliases.
 */
import type { RouteStrategy, RouteTarget } from '../lib/types.ts';

const ID_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;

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

function hasControlChar(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code <= 0x1f || code === 0x7f) return true;
  }
  return false;
}

export function buildRouteBody(
  draft: RouteDraft,
): { ok: true; body: Record<string, unknown> } | { ok: false; error: string } {
  const id = draft.id.trim();
  if (!ID_RE.test(id)) {
    return {
      ok: false,
      error: 'ID must start with lowercase alphanumeric and use lowercase letters, digits, hyphens, or underscores.',
    };
  }
  const displayName = draft.display_name.trim();
  if (!displayName || displayName.length > 80 || hasControlChar(displayName)) {
    return { ok: false, error: 'Display name must be 1 to 80 characters with no control characters.' };
  }
  if (draft.targets.length === 0 || draft.targets.length > 16) {
    return { ok: false, error: 'Add 1 to 16 model targets.' };
  }

  const seen = new Set<string>();
  const targets: RouteTarget[] = [];
  for (const row of draft.targets) {
    const resourceId = row.resource_id.trim();
    if (!ID_RE.test(resourceId)) {
      return { ok: false, error: `Invalid target model ID: ${row.resource_id}` };
    }
    if (seen.has(resourceId)) {
      return { ok: false, error: `Duplicate target model: ${resourceId}` };
    }
    seen.add(resourceId);

    const wRaw = row.weight.trim();
    const weight = wRaw === '' ? 100 : Number(wRaw);
    if (!/^\d+$/.test(wRaw === '' ? '100' : wRaw) || !Number.isSafeInteger(weight) || weight < 1 || weight > 10000) {
      return { ok: false, error: `Weight for ${resourceId} must be an integer from 1 to 10000.` };
    }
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
