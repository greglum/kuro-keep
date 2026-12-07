/**
 * What the connection form sends, as pure functions of the form: the create body, or for an edit
 * only the fields that changed. Each returns a problem to show instead when the form cannot be sent.
 */
import type { AuthKind, Connection } from '../lib/types.ts';
import { SECRET_REF, type PresetSpec } from './connectionPresets.ts';

export type Body = Record<string, unknown>;

const text = (f: FormData, name: string) => String(f.get(name) ?? '').trim();

function authBody(kind: AuthKind, header: string, secret: string): Body {
  if (kind === 'none') return { kind };
  if (kind === 'bearer' || kind === 'basic' || kind === 'api_key') return { kind, secret };
  return header ? { kind, secret, header } : { kind, secret };
}

/** The create body, or a problem to show. */
export function createBody(spec: PresetSpec, f: FormData, kind: AuthKind): Body | string {
  const body: Body = { id: text(f, 'id'), display_name: text(f, 'display_name'), protocol: spec.protocol };
  if (spec.preset) body['preset'] = spec.preset;
  if (spec.regionEndpoint) {
    body['region'] = text(f, 'region');
    if (spec.regionEndpoint === 'optional_override') {
      const base = text(f, 'base_url');
      if (base) {
        body['base_url'] = base;
        body['allow_private_network'] = f.get('allow_private_network') === 'on';
      }
    }
    return body;
  }
  const base = text(f, 'base_url');
  if (base) body['base_url'] = base;
  const version = text(f, 'api_version');
  if (version) body['api_version'] = version;
  const secret = text(f, 'secret');
  if (kind !== 'none' && !SECRET_REF.test(secret)) return SECRET_PROBLEM;
  body['auth'] = authBody(kind, text(f, 'header'), secret);
  body['allow_private_network'] = f.get('allow_private_network') === 'on';
  return body;
}

/** The changed fields only, or a problem to show. */
export function patchBody(c: Connection, spec: PresetSpec, f: FormData, kind: AuthKind): Body | string {
  const body: Body = {};
  const name = text(f, 'display_name');
  if (name !== c.display_name) body['display_name'] = name;
  const fields =
    spec.regionEndpoint === 'region_only'
      ? (['region'] as const)
      : spec.regionEndpoint === 'optional_override'
        ? (['region', 'base_url'] as const)
        : (['base_url', 'api_version'] as const);
  for (const field of fields) {
    if (field === 'api_version' && !spec.apiVersion && !c.api_version) continue;
    const v = text(f, field);
    if (v !== (c[field] ?? '')) body[field] = v === '' ? null : v;
  }
  if (spec.regionEndpoint === 'optional_override') {
    const priv = Boolean(text(f, 'base_url')) && f.get('allow_private_network') === 'on';
    if (priv !== c.allow_private_network) body['allow_private_network'] = priv;
  } else if (!spec.regionEndpoint) {
    const header = text(f, 'header');
    const secret = text(f, 'secret');
    const headerChanged = kind === 'api_key_header' && header !== (c.auth.header ?? '');
    if (secret || kind !== c.auth.kind || headerChanged) {
      const ref = secret || c.auth.secret?.ref || '';
      if (kind !== 'none' && !SECRET_REF.test(ref)) return SECRET_PROBLEM;
      body['auth'] = authBody(kind, header, ref);
    }
    const priv = f.get('allow_private_network') === 'on';
    if (priv !== c.allow_private_network) body['allow_private_network'] = priv;
  }
  return Object.keys(body).length > 0 ? body : 'Nothing to save: no field changed.';
}

const SECRET_PROBLEM =
  'The key needs a reference, not the key itself: env:KUROKEEP_CONN_<NAME> (or env:MW_CONN_<NAME>), or file: and a path inside the server’s connections directory.';
