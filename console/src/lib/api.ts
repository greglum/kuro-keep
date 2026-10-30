/**
 * The one HTTP client. Every call is same-origin with cookies; mutations carry `x-csrf-token`
 * from the session (GET /me in management mode, GET /app in app mode). Errors arrive as
 * `{error: {code, message, request_id}}` and become an ApiError with a `kind` the views map to
 * an honest state.
 */
import type { RuntimeConfig } from './config.ts';

export type ErrorKind = 'unauthenticated' | 'denied' | 'validation' | 'conflict' | 'budget' | 'not_found' | 'unavailable';

export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly requestId: string;
  readonly kind: ErrorKind;

  constructor(status: number, code: string, message: string, requestId: string) {
    super(message);
    this.status = status;
    this.code = code;
    this.requestId = requestId;
    this.kind = kindOf(status, code);
  }
}

export function kindOf(status: number, code: string): ErrorKind {
  if (code === 'unauthenticated' || status === 401) return 'unauthenticated';
  if (['forbidden', 'app_context_mismatch', 'csrf_failed'].includes(code) || status === 403) return 'denied';
  if (['validation_failed', 'unsupported_capability', 'key_expired'].includes(code) || status === 422) return 'validation';
  if (code === 'conflict' || code === 'idempotency_conflict' || status === 409) return 'conflict';
  if (code === 'allowance_exhausted' || status === 429) return 'budget';
  if (code === 'not_found' || status === 404) return 'not_found';
  return 'unavailable';
}

export interface ApiResult<T> {
  data: T;
  requestId: string;
}

let config: RuntimeConfig | null = null;
let csrfToken = '';

export function configure(next: RuntimeConfig): void {
  config = next;
}

export function setCsrfToken(token: string): void {
  csrfToken = token;
}

export function runtime(): RuntimeConfig {
  if (!config) throw new Error('The console started before its configuration loaded.');
  return config;
}

/** Sign-in URL on this origin. `return_to` is a relative path; the hash route is kept separately. */
export function signInUrl(): string {
  const c = runtime();
  try {
    sessionStorage.setItem('mw-return-hash', location.hash);
  } catch {
    // Storage can be blocked; the console then opens on its first view after sign-in.
  }
  const login = c.mode === 'app' ? '/_mw/auth/login' : '/auth/login';
  return `${login}?return_to=${encodeURIComponent(c.basePath)}`;
}

export function signOutPath(): string {
  return runtime().mode === 'app' ? '/_mw/auth/logout' : '/auth/logout';
}

/** Restore the hash route saved before sign-in, once. */
export function restoreReturnHash(): void {
  try {
    const saved = sessionStorage.getItem('mw-return-hash');
    sessionStorage.removeItem('mw-return-hash');
    if (saved && saved.startsWith('#/') && location.hash === '') location.replace(saved);
  } catch {
    // Nothing saved or storage blocked.
  }
}

/** `v1.<unix_seconds>.<random>`, one per explicit run. */
export function idempotencyKey(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  const random = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
  return `v1.${Math.floor(Date.now() / 1000)}.${random}`;
}

export function mutationHeaders(extra: Record<string, string> = {}): Record<string, string> {
  return { 'x-csrf-token': csrfToken, ...extra };
}

/** Turn a non-2xx response into an ApiError, reading the envelope when there is one. */
export async function errorFrom(res: Response): Promise<ApiError> {
  const headerId = res.headers.get('x-mw-request-id') ?? '';
  try {
    if ((res.headers.get('content-type') ?? '').includes('application/json')) {
      const body = (await res.json()) as { error?: { code?: string; message?: string; request_id?: string } };
      const e = body.error;
      if (e) return new ApiError(res.status, e.code ?? '', e.message ?? res.statusText, e.request_id ?? headerId);
    }
  } catch {
    // Fall through to the status-only error.
  }
  return new ApiError(res.status, '', `The server answered ${res.status} without details.`, headerId);
}

export interface RequestOptions {
  method?: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE';
  body?: unknown;
  query?: Record<string, string | number | undefined>;
  headers?: Record<string, string>;
  signal?: AbortSignal;
}

export function apiUrl(path: string, query?: RequestOptions['query']): string {
  const url = `${runtime().apiBase}${path}`;
  if (!query) return url;
  const params = new URLSearchParams();
  for (const [k, v] of Object.entries(query)) if (v !== undefined && v !== '') params.set(k, String(v));
  const qs = params.toString();
  return qs ? `${url}?${qs}` : url;
}

export async function request<T>(path: string, opts: RequestOptions = {}): Promise<ApiResult<T>> {
  const method = opts.method ?? 'GET';
  const headers: Record<string, string> = { accept: 'application/json', ...opts.headers };
  if (method !== 'GET') Object.assign(headers, mutationHeaders());
  if (opts.body !== undefined) headers['content-type'] = 'application/json';
  let res: Response;
  try {
    res = await fetch(apiUrl(path, opts.query), {
      method,
      headers,
      credentials: 'same-origin',
      body: opts.body === undefined ? null : JSON.stringify(opts.body),
      signal: opts.signal ?? null,
    });
  } catch (err) {
    if (err instanceof DOMException && err.name === 'AbortError') throw err;
    throw new ApiError(0, 'unavailable', 'The server could not be reached. Check the connection and try again.', '');
  }
  if (!res.ok) throw await errorFrom(res);
  const requestId = res.headers.get('x-mw-request-id') ?? '';
  if (res.status === 204) return { data: undefined as T, requestId };
  const data = (await res.json()) as T & { request_id?: string };
  return { data, requestId: requestId || (typeof data?.request_id === 'string' ? data.request_id : '') };
}

/** Paged list shape every list route answers with. */
export interface Page<T> {
  items: T[];
  next_cursor?: string | null;
}
