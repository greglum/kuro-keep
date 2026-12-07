/** Workbench calls on the app origin. Each is one governed operation the server authorizes. */
import { ApiError, idempotencyKey, request } from '../lib/api.ts';
import type { DecideResult, SearchQueryResult, SqlParam, SqlResult, VectorResult } from '../lib/types.ts';

export type ParamValue = string | number | boolean | null;

/**
 * Parse a positive integer from form data or text state, bounded to `[min, max]`.
 * Blank strings, non-integers, non-finite numbers, and zero or negative values return `fallback`.
 */
export function positiveInt(
  raw: FormDataEntryValue | number | null | undefined,
  fallback: number,
  min: number,
  max: number,
): number {
  if (raw == null || (typeof raw !== 'string' && typeof raw !== 'number')) return fallback;
  const n = typeof raw === 'number' ? raw : raw.trim() === '' ? Number.NaN : Number(raw.trim());
  if (!Number.isFinite(n) || !Number.isInteger(n) || n <= 0) return fallback;
  return Math.min(max, Math.max(min, n));
}

/** Convert form text into the declared parameter type; returns an error message or the value. */
export function coerce(param: SqlParam, raw: FormDataEntryValue | null): { value: ParamValue } | { error: string } {
  const text = typeof raw === 'string' ? raw.trim() : '';
  // A required bool is a checkbox ('on' or absent). An optional bool is a select whose blank
  // choice sends null, which the server binds as SQL NULL, the same as leaving it out.
  if (param.type === 'bool') return { value: param.required ? raw === 'on' : text === '' ? null : text === 'true' };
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

/** Read typed parameters from a form. Returns the first error or the values. */
export function readParams(
  form: FormData,
  params: SqlParam[],
  prefix: string,
): { params: Record<string, ParamValue> } | { error: string } {
  const entries: [string, ParamValue][] = [];
  for (const p of params) {
    const r = coerce(p, form.get(`${prefix}${p.name}`));
    if ('error' in r) return r;
    entries.push([p.name, r.value]);
  }
  return { params: Object.fromEntries(entries) };
}

export function runSql(resource: string, operation: string, params: Record<string, ParamValue>, signal?: AbortSignal) {
  return request<SqlResult>(`/sql/${encodeURIComponent(resource)}/${encodeURIComponent(operation)}`, {
    method: 'POST',
    body: { params },
    ...(signal ? { signal } : {}),
  });
}

/** What a search needs: the resource, the corpus, and whether `search.query` is granted (the one
 * route for every store) or only the original pgvector route. */
export interface SearchTarget {
  resource: string;
  corpus: string;
  contract: 'search.query' | 'vector.search';
  /** The original route is granted too, so a `search.query` refusal can fall back to it. */
  legacy?: boolean;
}

/** Search embeds the query, an accounted model call, so it carries its own idempotency key. Both
 * routes answer in the same shape here: `search.query` results become matches. */
export async function runSearch(t: SearchTarget, query: string, k: number, signal?: AbortSignal) {
  const init = { method: 'POST' as const, headers: { 'idempotency-key': idempotencyKey() }, ...(signal ? { signal } : {}) };
  const resource = encodeURIComponent(t.resource);
  if (t.contract === 'vector.search') {
    return request<VectorResult>(`/vector/${resource}/search`, { ...init, body: { corpus: t.corpus, query, k, filters: {} } });
  }
  let r;
  try {
    r = await request<SearchQueryResult>(`/search/${resource}/query`, { ...init, body: { corpus: t.corpus, query, k } });
  } catch (err) {
    // A revision saved before search.query existed may not serve it yet; the original route does.
    if (t.legacy && err instanceof ApiError && err.code === 'unsupported_capability') {
      return runSearch({ ...t, contract: 'vector.search' }, query, k, signal);
    }
    throw err;
  }
  const data: VectorResult = {
    matches: r.data.results.map((x) => ({
      document_id: x.source.document_id,
      title: x.source.title ?? '',
      source_ref: x.source.uri ?? '',
      chunk: x.source.chunk,
      text: x.text,
      score: x.score,
    })),
    trace: r.data.trace,
    ...(r.data.request_id ? { request_id: r.data.request_id } : {}),
  };
  return { ...r, data };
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
