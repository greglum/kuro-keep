/** Workbench calls on the app origin. Each is one governed operation the server authorizes. */
import { idempotencyKey, request } from '../lib/api.ts';
import type { DecideResult, SqlParam, SqlResult, VectorResult } from '../lib/types.ts';

export type ParamValue = string | number | boolean | null;

/** Convert form text into the declared parameter type; returns an error message or the value. */
export function coerce(param: SqlParam, raw: FormDataEntryValue | null): { value: ParamValue } | { error: string } {
  const text = typeof raw === 'string' ? raw.trim() : '';
  if (param.type === 'bool') return { value: raw === 'on' };
  if (text === '') return param.required ? { error: `${param.name} is required.` } : { value: null };
  if (param.type === 'int') {
    if (!/^-?\d+$/.test(text)) return { error: `${param.name} must be a whole number.` };
    const n = Number(text);
    return Number.isSafeInteger(n) ? { value: n } : { error: `${param.name} is too large.` };
  }
  if (param.type === 'date') {
    return /^\d{4}-\d{2}-\d{2}$/.test(text) ? { value: text } : { error: `${param.name} must be a date.` };
  }
  return { value: text };
}

export function runSql(resource: string, operation: string, params: Record<string, ParamValue>, signal?: AbortSignal) {
  return request<SqlResult>(`/sql/${encodeURIComponent(resource)}/${encodeURIComponent(operation)}`, {
    method: 'POST',
    body: { params },
    ...(signal ? { signal } : {}),
  });
}

/** Search embeds the query, an accounted model call, so it carries its own idempotency key. */
export function runSearch(resource: string, corpus: string, query: string, k: number, signal?: AbortSignal) {
  return request<VectorResult>(`/vector/${encodeURIComponent(resource)}/search`, {
    method: 'POST',
    body: { corpus, query, k, filters: {} },
    headers: { 'idempotency-key': idempotencyKey() },
    ...(signal ? { signal } : {}),
  });
}

/** One typed decision, a paid call with its own idempotency key. A blank context is left out. */
export function runDecide(resource: string, input: string, context: string, signal?: AbortSignal) {
  return request<DecideResult>(`/models/${encodeURIComponent(resource)}/decide`, {
    method: 'POST',
    body: context ? { input, context } : { input },
    headers: { 'idempotency-key': idempotencyKey() },
    ...(signal ? { signal } : {}),
  });
}
