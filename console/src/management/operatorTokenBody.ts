/**
 * Validation and request-body builder for scoped operator token minting and status display.
 */
import type { OperatorScope, OperatorToken } from '../lib/types.ts';
import { hasControlChar } from '../lib/validate.ts';

export const OPERATOR_SCOPES: { value: OperatorScope; label: string }[] = [
  { value: 'admin.read', label: 'admin.read' },
  { value: 'metrics.scrape', label: 'metrics.scrape' },
  { value: 'releases.publish', label: 'releases.publish' },
  { value: 'admin.ops', label: 'admin.ops' },
];

export const TTL_PRESETS: { hours: number; label: string }[] = [
  { hours: 1, label: '1h' },
  { hours: 8, label: '8h (default)' },
  { hours: 24, label: '24h' },
  { hours: 168, label: '7d' },
  { hours: 720, label: '30d' },
];

export interface OperatorTokenDraft {
  name: string;
  scopes: OperatorScope[];
  ttlHours: number;
}

export function buildOperatorTokenBody(
  draft: OperatorTokenDraft,
): { ok: true; body: { name: string; scopes: OperatorScope[]; ttl_hours: number } } | { ok: false; error: string } {
  const name = draft.name.trim();
  if (!name || name.length > 80 || hasControlChar(name)) {
    return { ok: false, error: 'Name must be 1 to 80 characters with no control characters.' };
  }
  const scopes = OPERATOR_SCOPES.map((s) => s.value).filter((s) => draft.scopes.includes(s));
  if (scopes.length === 0) {
    return { ok: false, error: 'Select at least one scope.' };
  }
  if (!Number.isInteger(draft.ttlHours) || draft.ttlHours < 1 || draft.ttlHours > 720) {
    return { ok: false, error: 'TTL must be between 1 and 720 hours.' };
  }
  return {
    ok: true,
    body: {
      name,
      scopes,
      ttl_hours: draft.ttlHours,
    },
  };
}

export function operatorTokenStatus(
  token: Pick<OperatorToken, 'revoked_at' | 'expires_at'>,
  nowMs: number = Date.now(),
): 'Active' | 'Revoked' | 'Expired' {
  if (token.revoked_at) return 'Revoked';
  const t = Date.parse(token.expires_at);
  if (!Number.isNaN(t) && t <= nowMs) return 'Expired';
  return 'Active';
}
