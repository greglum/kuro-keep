/**
 * Pure filter-state helpers and query/export payload builders for Operations -> Requests and Audit.
 * Ensures the live table view and audited CSV export always apply the exact same active filters.
 */

export const EXPORT_WINDOWS = [7, 30, 90] as const;
export type ExportDays = (typeof EXPORT_WINDOWS)[number];

export const REQUEST_OUTCOMES = [
  'ok',
  'started',
  'process_restart',
  'client_disconnect',
  'slow_client',
  'allowance_exhausted',
  'app_context_mismatch',
  'conflict',
  'csrf_failed',
  'decision_invalid',
  'egress_budget_exhausted',
  'forbidden',
  'idempotency_conflict',
  'internal',
  'key_expired',
  'not_found',
  'overloaded',
  'storage_pressure',
  'unauthenticated',
  'unavailable',
  'unknown_origin',
  'unsupported_capability',
  'unsupported_option',
  'upstream_failed',
  'validation_failed',
] as const;

export const AUDIT_TARGET_KINDS = [
  'api_key',
  'app',
  'audit',
  'connection',
  'corpus',
  'corpus_document',
  'grant',
  'group',
  'guardrail_lock',
  'guardrail_policy',
  'model_route',
  'origin',
  'paid_operation',
  'principal',
  'principal_budget',
  'prompt',
  'release',
  'requests',
  'resource',
  'session',
] as const;

export interface RequestFilters {
  app: string;
  resource: string;
  outcome: string;
}

export interface AuditFilters {
  outcome: string;
  targetKind: string;
  targetId: string;
  actor: string;
  action: string;
}

export const EMPTY_REQUEST_FILTERS: RequestFilters = { app: '', resource: '', outcome: '' };
export const EMPTY_AUDIT_FILTERS: AuditFilters = { outcome: '', targetKind: '', targetId: '', actor: '', action: '' };

export type AuditTargetKind = (typeof AUDIT_TARGET_KINDS)[number];
export type AuditTarget = Pick<AuditFilters, 'targetKind' | 'targetId'>;

export function auditTargetPreset(parts: string[]): AuditTarget | null {
  if (parts.length === 0) return { targetKind: '', targetId: '' };
  const [targetKind, targetId] = parts;
  if (parts.length !== 2 || !targetKind || !AUDIT_TARGET_KINDS.some((kind) => kind === targetKind)) return null;
  if (!targetId?.trim() || /\p{Cc}/u.test(targetId)) return null;
  return { targetKind, targetId: targetId.trim() };
}

function opt(v: string): string | undefined {
  const t = v.trim();
  return t ? t : undefined;
}

export function hasRequestFilters(f: RequestFilters): boolean {
  return Boolean(opt(f.app) || opt(f.resource) || opt(f.outcome));
}

export function hasAuditFilters(f: AuditFilters): boolean {
  return Boolean(opt(f.outcome) || opt(f.targetKind) || opt(f.actor) || opt(f.action));
}

export function buildRequestsQuery(
  f: RequestFilters,
  cursor: string | undefined,
  limit: number,
): Record<string, string | number | undefined> {
  return {
    limit,
    cursor,
    app: opt(f.app),
    resource: opt(f.resource),
    outcome: opt(f.outcome),
  };
}

export function buildRequestsExportBody(
  f: RequestFilters,
  days: ExportDays,
  limit: number,
): Record<string, string | number> {
  const body: Record<string, string | number> = { days, limit };
  const app = opt(f.app);
  const resource = opt(f.resource);
  const outcome = opt(f.outcome);
  if (app) body.app = app;
  if (resource) body.resource = resource;
  if (outcome) body.outcome = outcome;
  return body;
}

export function buildAuditQuery(
  f: AuditFilters,
  cursor: string | undefined,
  limit: number,
): Record<string, string | number | undefined> {
  const targetKind = opt(f.targetKind);
  return {
    limit,
    cursor,
    outcome: opt(f.outcome),
    target_kind: targetKind,
    target_id: targetKind ? opt(f.targetId) : undefined,
    actor: opt(f.actor),
    action: opt(f.action),
  };
}

export function buildAuditExportBody(
  f: AuditFilters,
  days: ExportDays,
  limit: number,
): Record<string, string | number> {
  const body: Record<string, string | number> = { days, limit };
  const outcome = opt(f.outcome);
  const targetKind = opt(f.targetKind);
  const targetId = targetKind ? opt(f.targetId) : undefined;
  const actor = opt(f.actor);
  const action = opt(f.action);
  if (outcome) body.outcome = outcome;
  if (targetKind) body.target_kind = targetKind;
  if (targetId) body.target_id = targetId;
  if (actor) body.actor = actor;
  if (action) body.action = action;
  return body;
}

/** Deterministic loader key that never collides on values containing delimiter characters. */
export function recordsLoaderKey(prefix: string, params: Record<string, string | number | undefined>): string {
  return `${prefix}:${JSON.stringify(params)}`;
}
