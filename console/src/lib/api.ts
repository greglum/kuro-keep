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
  /** The request body field at fault: a JSON pointer such as `/id`, or '' when none is named. */
  readonly field: string;
  /** One short sentence of what to do, when the server gives one. */
  readonly fix: string;

  constructor(status: number, code: string, message: string, requestId: string, detail: { field?: string; fix?: string } = {}) {
    super(message);
    this.status = status;
    this.code = code;
    this.requestId = requestId;
    this.kind = kindOf(status, code);
    this.field = detail.field ?? '';
    this.fix = detail.fix ?? '';
  }
}

/** The form control name an error's `field` points at: the last segment of a JSON pointer
 * (`/params/region` names `region`), or the value itself when it is a bare name (`id`). */
export function fieldName(field: string): string {
  const last = field.split('/').pop() ?? '';
  return last.replace(/~1/g, '/').replace(/~0/g, '~');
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
export function signInHref(): string {
  const c = runtime();
  const login = c.mode === 'app' ? '/_mw/auth/login' : '/auth/login';
  return `${login}?return_to=${encodeURIComponent(c.basePath)}`;
}

/** Keep the current view so sign-in returns to it. Call when sign-in starts, not on render. */
export function saveReturnHash(): void {
  try {
    sessionStorage.setItem('mw-return-hash', location.hash);
  } catch {
    // Storage can be blocked; the console then opens on its first view after sign-in.
  }
}

export function signIn(): void {
  saveReturnHash();
  location.assign(signInHref());
}

function signOutPath(): string {
  return runtime().mode === 'app' ? '/_mw/auth/logout' : '/auth/logout';
}

/**
 * Whether this browser had a session here before. The server answers 401 the same way for "never
 * signed in" and "session ended", so the console remembers a successful session check and, when a
 * later load finds no session, signs in again instead of showing the signed-out page. The flag is
 * cleared before the redirect, so a failed sign-in lands on the signed-out page, never in a loop.
 */
const SEEN = 'mw-had-session';

export function rememberSession(): void {
  try {
    localStorage.setItem(SEEN, '1');
  } catch {
    // Without storage an ended session shows the signed-out page instead.
  }
}

export function takeEndedSession(): boolean {
  try {
    const seen = localStorage.getItem(SEEN) === '1';
    localStorage.removeItem(SEEN);
    return seen;
  } catch {
    return false;
  }
}

/**
 * The server revokes the session and answers `{redirect}`, the identity provider's sign-out URL.
 * The browser must navigate there itself: only a top-level visit carries the provider's cookies,
 * so only that ends its session and makes the next sign-in ask for the password again.
 */
export async function signOut(): Promise<void> {
  try {
    localStorage.removeItem(SEEN);
  } catch {
    // Nothing stored.
  }
  let target: string | null = null;
  try {
    const post = () => fetch(signOutPath(), { method: 'POST', credentials: 'same-origin', headers: mutationHeaders() });
    let res = await post();
    // Only an explicit pre-handler CSRF refusal is safe to retry; any other failure may follow revocation.
    if (res.status === 403 && (await errorFrom(res)).code === 'csrf_failed' && (await refreshCsrf())) {
      res = await post();
    }
    if (res.ok) target = await redirectFrom(res);
  } finally {
    if (target) location.assign(target);
    else location.reload();
  }
}

/** The sign-out answer's URL, when it is a same-origin path or an http(s) URL. */
async function redirectFrom(res: Response): Promise<string | null> {
  try {
    const body = (await res.json()) as { redirect?: unknown };
    const url = body.redirect;
    return typeof url === 'string' && /^(https?:\/\/|\/(?![/\\]))/i.test(url) ? url : null;
  } catch {
    return null;
  }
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

/**
 * Fetch a fresh CSRF token from the session check (GET /me or GET /app). A mutation refused with
 * `csrf_failed` was refused before it did anything, so it is safe to refresh and send it once more.
 */
export async function refreshCsrf(signal?: AbortSignal): Promise<boolean> {
  try {
    const res = await fetch(apiUrl(runtime().mode === 'app' ? '/app' : '/me'), {
      credentials: 'same-origin',
      headers: { accept: 'application/json' },
      signal: signal ?? null,
    });
    if (!res.ok) return false;
    const body = (await res.json()) as { csrf_token?: string };
    if (!body.csrf_token) return false;
    csrfToken = body.csrf_token;
    return true;
  } catch {
    return false;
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

export function isAbortError(err: unknown): boolean {
  return typeof err === 'object' && err !== null && 'name' in err && err.name === 'AbortError';
}

function bareStatusMessage(status: number): string {
  if (status === 408) return 'The request timed out before the server answered.';
  if (status === 413) return 'The request body is larger than the server allows.';
  return `The server answered ${status} without details.`;
}

/** Turn a non-2xx response into an ApiError, reading the envelope when there is one. */
export async function errorFrom(res: Response): Promise<ApiError> {
  const headerId = res.headers.get('x-mw-request-id') ?? '';
  try {
    if ((res.headers.get('content-type') ?? '').includes('application/json')) {
      const body = (await res.json()) as {
        error?: { code?: string; message?: string; request_id?: string; field?: unknown; fix?: unknown };
      };
      const e = body.error;
      if (e) {
        const detail = {
          ...(typeof e.field === 'string' ? { field: e.field } : {}),
          ...(typeof e.fix === 'string' ? { fix: e.fix } : {}),
        };
        return new ApiError(res.status, e.code ?? '', e.message ?? res.statusText, e.request_id ?? headerId, detail);
      }
    }
  } catch (err) {
    if (isAbortError(err)) throw err;
    // Fall through to the status-only error.
  }
  return new ApiError(res.status, '', bareStatusMessage(res.status), headerId);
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

export async function request<T>(path: string, opts: RequestOptions = {}, retried = false): Promise<ApiResult<T>> {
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
    if (isAbortError(err) || opts.signal?.aborted) throw err;
    throw new ApiError(0, 'unavailable', 'The server could not be reached. Check the connection and try again.', '');
  }
  if (!res.ok) {
    const err = await errorFrom(res);
    if (opts.signal?.aborted) throw new DOMException('Aborted', 'AbortError');
    if (err.code === 'csrf_failed' && !retried) {
      const ok = await refreshCsrf(opts.signal);
      if (opts.signal?.aborted) throw new DOMException('Aborted', 'AbortError');
      if (ok) return request<T>(path, opts, true);
    }
    throw err;
  }
  const requestId = res.headers.get('x-mw-request-id') ?? '';
  if (res.status === 204) return { data: undefined as T, requestId };
  const data = (await res.json()) as T & { request_id?: string };
  return { data, requestId: requestId || (typeof data?.request_id === 'string' ? data.request_id : '') };
}

export interface CsvDownloadResult {
  filename: string;
  truncated: boolean;
  bytes: number;
  requestId: string;
}

/**
 * Download an operator CSV export over POST (carrying management CSRF protection), triggering a
 * browser file save and returning truncation/size metadata for honest UI feedback.
 */
export async function downloadCsv(
  path: string,
  body: Record<string, unknown>,
  fallbackFilename: string,
  retried = false,
): Promise<CsvDownloadResult> {
  let res: Response;
  try {
    res = await fetch(apiUrl(path), {
      method: 'POST',
      headers: mutationHeaders({ accept: 'text/csv, application/json', 'content-type': 'application/json' }),
      credentials: 'same-origin',
      body: JSON.stringify(body),
    });
  } catch {
    throw new ApiError(0, 'unavailable', 'The server could not be reached. Check the connection and try again.', '');
  }
  if (!res.ok) {
    const err = await errorFrom(res);
    if (err.code === 'csrf_failed' && !retried && (await refreshCsrf())) {
      return downloadCsv(path, body, fallbackFilename, true);
    }
    throw err;
  }
  const text = await res.text();
  const disp = res.headers.get('content-disposition') ?? '';
  const match = /filename="([a-zA-Z0-9._-]+)"/.exec(disp);
  const filename = match?.[1] ?? fallbackFilename;
  const truncated = res.headers.get('x-kurokeep-truncated') === 'true';
  const requestId = res.headers.get('x-mw-request-id') ?? '';
  const blob = new Blob([text], { type: 'text/csv;charset=utf-8' });
  const url = URL.createObjectURL(blob);
  try {
    const link = document.createElement('a');
    link.href = url;
    link.download = filename;
    document.body.appendChild(link);
    link.click();
    link.remove();
  } finally {
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }
  return { filename, truncated, bytes: blob.size, requestId };
}

/** Paged list shape every list route answers with. */
export interface Page<T> {
  items: T[];
  /** Every list route answers with `next_cursor`; `cursor` remains optional as a fallback. */
  next_cursor?: string | null;
  cursor?: string | null;
}

export function nextCursor(page: Page<unknown>): string | null {
  return page.next_cursor ?? page.cursor ?? null;
}

/** Deterministic loader key that never collides on values containing delimiter characters. */
export function recordsLoaderKey(prefix: string, params: Record<string, string | number | undefined>): string {
  return `${prefix}:${JSON.stringify(params)}`;
}

/** Every list the console reads whole stops here (200 rows a page) and says so. */
const MAX_PAGES = 50;

/** A whole list, read page by page. `truncated` is true when it stopped at MAX_PAGES. */
export interface AllItems<T> {
  items: T[];
  truncated: boolean;
}

/** Read every page of a list route, following its next cursor with the largest page the server allows. */
export async function requestAll<T, P extends Page<T> = Page<T>>(
  path: string,
  opts: { signal?: AbortSignal; query?: RequestOptions['query'] } = {},
  onPage?: (page: P) => void,
): Promise<ApiResult<AllItems<T>>> {
  const items: T[] = [];
  let cursor: string | undefined;
  let requestId = '';
  for (let i = 0; i < MAX_PAGES; i += 1) {
    const r = await request<P>(path, { ...opts, query: { ...opts.query, limit: 200, cursor } });
    requestId ||= r.requestId;
    items.push(...r.data.items);
    onPage?.(r.data);
    const next = nextCursor(r.data);
    if (!next || next === cursor) return { data: { items, truncated: false }, requestId };
    cursor = next;
  }
  return { data: { items, truncated: true }, requestId };
}
