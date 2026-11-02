/**
 * Runtime configuration. Nothing here names a domain: the server that hosts the console serves
 * `config.json` next to index.html, and the console reads it relative to the document.
 *
 * Mode detection, in order:
 * 1. `config.json` with `mode: "app"` selects app mode; any other valid file selects management.
 * 2. Without a usable `config.json`, `GET /_mw/api/v1/app` answering with JSON (200, or an error
 *    envelope such as 401 `unauthenticated`) means this is an app origin.
 * 3. Otherwise management mode with the default API base.
 */

export type Mode = 'management' | 'app';

export interface RuntimeConfig {
  mode: Mode;
  /** API prefix on this origin: `/api/v1` (management) or `/_mw/api/v1` (app). */
  apiBase: string;
  /** Path the console's index.html is served from, starting and ending with `/`. */
  basePath: string;
  /** Management origin (`https` only), for app-mode links to the console. Empty when unknown or not `https`. */
  managementOrigin: string;
  /** Path the console is served from on the management origin (its `basePath` there). Defaults to `/`. */
  managementBasePath: string;
  /** Workbench app on its own origin, for the management Workbench view. */
  workbench: { app: string; url: string } | null;
}

const APP_API = '/_mw/api/v1';
const MANAGEMENT_API = '/api/v1';

/**
 * A path on this origin. `//host` and `/\host` (browsers read a backslash as a slash) name another
 * origin, and browsers drop tabs and newlines, so `/\t/host` would too.
 */
function onThisOrigin(value: unknown): value is string {
  return (
    typeof value === 'string' && value.startsWith('/') && !/[\t\n\r]/.test(value) && value[1] !== '/' && value[1] !== '\\'
  );
}

function cleanPath(value: unknown, fallback: string): string {
  if (!onThisOrigin(value)) return fallback;
  return value.endsWith('/') ? value : `${value}/`;
}

function cleanApi(value: unknown, fallback: string): string {
  if (!onThisOrigin(value)) return fallback;
  return value.replace(/\/+$/, '');
}

/** An origin from config.json. The management origin must be `https`; it carries the operator's session. */
function cleanOrigin(value: unknown, httpsOnly = false): string {
  if (typeof value !== 'string' || value === '') return '';
  try {
    const url = new URL(value);
    if (url.protocol === 'https:' || (!httpsOnly && url.protocol === 'http:')) return url.origin;
    return '';
  } catch {
    return '';
  }
}

/** The document's own directory, used when config.json does not state a base path. */
function documentBase(): string {
  const path = new URL(document.baseURI).pathname;
  return path.slice(0, path.lastIndexOf('/') + 1) || '/';
}

async function fetchJson(url: string): Promise<{ status: number; body: unknown } | null> {
  try {
    const res = await fetch(url, { credentials: 'same-origin', headers: { accept: 'application/json' } });
    if (!(res.headers.get('content-type') ?? '').includes('application/json')) return null;
    return { status: res.status, body: await res.json() };
  } catch {
    return null;
  }
}

export function parseConfig(raw: Record<string, unknown>): RuntimeConfig {
  const mode: Mode = raw['mode'] === 'app' ? 'app' : 'management';
  const wb = raw['workbench'];
  let workbench: RuntimeConfig['workbench'] = null;
  if (wb && typeof wb === 'object') {
    const w = wb as Record<string, unknown>;
    const url = cleanOrigin(w['url']);
    if (typeof w['app'] === 'string' && url) workbench = { app: w['app'], url };
  }
  return {
    mode,
    apiBase: cleanApi(raw['apiBase'], mode === 'app' ? APP_API : MANAGEMENT_API),
    basePath: cleanPath(raw['basePath'], documentBase()),
    managementOrigin: cleanOrigin(raw['managementOrigin'], true),
    managementBasePath: cleanPath(raw['managementBasePath'], '/'),
    workbench,
  };
}

export async function loadConfig(): Promise<RuntimeConfig> {
  const file = await fetchJson(new URL('config.json', document.baseURI).href);
  if (file && file.status === 200 && file.body && typeof file.body === 'object') {
    return parseConfig(file.body as Record<string, unknown>);
  }
  // An app origin answers 200 (signed in) or 401 (signed out). A management origin answers this
  // path with 404 or 421, or not with JSON at all.
  const probe = await fetchJson(`${APP_API}/app`);
  const isApp = probe != null && (probe.status === 200 || probe.status === 401);
  return parseConfig({ mode: isApp ? 'app' : 'management' });
}
