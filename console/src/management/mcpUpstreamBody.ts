/**
 * An upstream MCP record as the server lists it, and what its form sends: the create body, or for
 * an edit only the fields that changed. No form body carries `enabled`: the tools panel turns an
 * upstream on or off (McpUpstreamTools.tsx). A bearer
 * secret is always a reference; text that is not one is refused here and never leaves the browser.
 */
import type { CredentialView } from '../lib/types.ts';
import { SECRET_REF } from './connectionPresets.ts';

export type UpstreamAuthKind = 'none' | 'bearer';

/** One row of `GET /admin/mcp-upstreams`. The secret is a reference and whether it resolves. */
export interface McpUpstream {
  id: string;
  display_name: string;
  endpoint_url: string;
  auth: { kind: UpstreamAuthKind; secret: CredentialView | null };
  allow_private_network: boolean;
  enabled: boolean;
  updated_at: string;
}

/** The answer of `POST /admin/mcp-upstreams/{id}/discover`. Tool text is untrusted upstream content. */
export interface McpToolDiscovery {
  id: string;
  protocol_version: string;
  pages: number;
  tools: { name: string; description?: string; input_schema: unknown }[];
}

export interface UpstreamDraft {
  id: string;
  display_name: string;
  endpoint_url: string;
  kind: UpstreamAuthKind;
  /** The reference as typed. Blank on an edit keeps the stored one. */
  secret: string;
  allow_private_network: boolean;
}

/** `field` is the pointer of the control at fault, or '' for the whole form. */
export interface Problem {
  problem: string;
  field: string;
}

export type BodyResult = { body: Record<string, unknown> } | Problem;

export const SECRET_FIELD = '/auth/secret';

const NOT_A_REFERENCE: Problem = {
  field: SECRET_FIELD,
  problem:
    'Enter a reference, not the token itself: env:KUROKEEP_CONN_<NAME>, or file: and a path inside the server’s connections directory.',
};

/** File paths may hold spaces. The server also refuses `..` in one, but without naming the field. */
const isReference = (secret: string) => (SECRET_REF.test(secret) || /^file:\/./.test(secret)) && !secret.includes('..');

/** The text to send, or null when the operator left the stored value as it was. */
function edited(typed: string, stored: string): string | null {
  const text = typed.trim();
  return typed === stored || text === stored ? null : text;
}

function authBody(kind: UpstreamAuthKind, secret: string): Record<string, unknown> | Problem {
  if (kind === 'none') return { kind };
  return isReference(secret) ? { kind, secret } : NOT_A_REFERENCE;
}

export function createUpstreamBody(d: UpstreamDraft): BodyResult {
  const auth = authBody(d.kind, d.secret.trim());
  if ('problem' in auth) return auth as Problem;
  return {
    body: {
      id: d.id.trim(),
      display_name: d.display_name.trim(),
      endpoint_url: d.endpoint_url.trim(),
      auth,
      allow_private_network: d.allow_private_network,
    },
  };
}

export function patchUpstreamBody(u: McpUpstream, d: UpstreamDraft): BodyResult {
  const body: Record<string, unknown> = {};
  const name = edited(d.display_name, u.display_name);
  if (name !== null) body['display_name'] = name;
  const url = edited(d.endpoint_url, u.endpoint_url);
  if (url !== null) body['endpoint_url'] = url;
  const secret = d.secret.trim();
  if (d.kind !== u.auth.kind || (d.kind === 'bearer' && secret !== '')) {
    const auth = authBody(d.kind, secret);
    if ('problem' in auth) return auth as Problem;
    body['auth'] = auth;
  }
  if (d.allow_private_network !== u.allow_private_network) body['allow_private_network'] = d.allow_private_network;
  return Object.keys(body).length > 0 ? { body } : { problem: 'Nothing to save: no field changed.', field: '' };
}
