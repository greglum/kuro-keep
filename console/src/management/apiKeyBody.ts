/**
 * Validation and request-body builder for virtual API key creation and status display.
 */
import type { ApiKey } from '../lib/types.ts';
import { hasControlChar, parseBoundedInt } from '../lib/validate.ts';

export interface ApiKeyDraft {
  name: string;
  app_id: string;
  principal_id: string;
  generate: boolean;
  embed: boolean;
  sqlQuery?: boolean;
  searchQuery?: boolean;
  vectorSearch?: boolean;
  /** `mcp.call`: approved and granted upstream MCP tools on `/mcp`. */
  mcpCall?: boolean;
  rpm: string;
  tpm?: string;
  monthlyUsd: string;
  expiresDays: string;
}

export function buildApiKeyBody(
  draft: ApiKeyDraft,
): { ok: true; body: Record<string, unknown> } | { ok: false; error: string } {
  const name = draft.name.trim();
  if (!name || name.length > 80 || hasControlChar(name)) {
    return { ok: false, error: 'Name must be 1 to 80 characters with no control characters.' };
  }
  if (!draft.app_id) return { ok: false, error: 'Choose an app.' };
  if (!draft.principal_id) return { ok: false, error: 'Choose a person.' };

  const scopes: string[] = [];
  if (draft.generate) scopes.push('model.generate');
  if (draft.embed) scopes.push('model.embed');
  if (draft.sqlQuery) scopes.push('sql.query');
  if (draft.searchQuery) scopes.push('search.query');
  if (draft.vectorSearch) scopes.push('vector.search');
  if (draft.mcpCall) scopes.push('mcp.call');
  if (scopes.length === 0) return { ok: false, error: 'Select at least one scope.' };

  const body: Record<string, unknown> = {
    name,
    app_id: draft.app_id,
    principal_id: draft.principal_id,
    scopes,
  };

  const rpmText = draft.rpm.trim();
  if (rpmText !== '') {
    const rpm = parseBoundedInt(rpmText, 'RPM limit', 1, 100_000);
    if (typeof rpm === 'string') return { ok: false, error: rpm };
    body['rpm_limit'] = rpm;
  }

  const tpmText = (draft.tpm ?? '').trim();
  if (tpmText !== '') {
    const tpm = parseBoundedInt(tpmText, 'TPM limit', 1, 100_000_000);
    if (typeof tpm === 'string') return { ok: false, error: tpm };
    body['tpm_limit'] = tpm;
  }

  const usdText = draft.monthlyUsd.trim();
  if (usdText !== '') {
    const usd = Number(usdText);
    if (!Number.isFinite(usd) || usd < 0 || usd > 1_000_000) {
      return { ok: false, error: 'Monthly budget must be a dollar amount from 0 to 1000000.' };
    }
    body['monthly_budget_micros'] = Math.round(usd * 1_000_000);
  }

  const expText = draft.expiresDays.trim();
  if (expText !== '') {
    const days = parseBoundedInt(expText, 'Expiry days', 1, 3650);
    if (typeof days === 'string') return { ok: false, error: days };
    body['expires_in_days'] = days;
  }

  return { ok: true, body };
}

export function apiKeyStatus(key: Pick<ApiKey, 'revoked_at' | 'expires_at'>, nowMs: number = Date.now()): 'Active' | 'Revoked' | 'Expired' {
  if (key.revoked_at) return 'Revoked';
  if (key.expires_at) {
    const t = Date.parse(key.expires_at);
    if (!Number.isNaN(t) && t <= nowMs) return 'Expired';
  }
  return 'Active';
}
