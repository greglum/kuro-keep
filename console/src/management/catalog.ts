/**
 * The resource catalog's groups: what an app can do with a resource, not which vendor runs it.
 * A model sits in every model group whose capability it serves. Vendor and host come from the
 * resource's connection, or from its inline provider.
 */
import { href } from '../lib/router.ts';
import type { Connection, DecideOutput, Resource } from '../lib/types.ts';
import { presetOf } from './connectionPresets.ts';
import { ENGINES, engineOf } from './sqlConfig.ts';

export type GroupId = 'language' | 'embedding' | 'decision' | 'sql' | 'search';

export interface Group {
  id: GroupId;
  label: string;
  /** The operation an app calls, and the capability that puts a resource in this group. */
  capability: string;
  kind: Resource['kind'];
  intro: string;
  /** Singular, for "Add a …"; every noun takes a plain -s plural ("No SQL databases yet"). */
  noun: string;
}

export const GROUPS: Group[] = [
  {
    id: 'language',
    label: 'Language models',
    capability: 'model.generate',
    kind: 'model',
    intro: 'Text generation, admitted against each app’s allowance.',
    noun: 'language model',
  },
  {
    id: 'embedding',
    label: 'Embedding models',
    capability: 'model.embed',
    kind: 'model',
    intro: 'Vectors for search and corpora, admitted against each app’s allowance.',
    noun: 'embedding model',
  },
  {
    id: 'decision',
    label: 'Decision models',
    capability: 'model.decide',
    kind: 'model',
    intro: 'Typed answers: a label, a score or JSON checked against a schema, admitted against each app’s allowance.',
    noun: 'decision model',
  },
  {
    id: 'sql',
    label: 'SQL databases',
    capability: 'sql.query',
    kind: 'sql',
    intro: 'Named, typed, read-only queries against approved views.',
    noun: 'SQL database',
  },
  {
    id: 'search',
    label: 'Search',
    capability: 'search.query',
    kind: 'vector',
    intro: 'Corpora in pgvector or a vector store, searched with visibility filtered before ranking.',
    noun: 'search resource',
  },
];

/** Routes from before the catalog named kinds; they open the matching group. */
const OLD_ROUTES = new Map<string, GroupId>([
  ['model', 'language'],
  ['vector', 'search'],
  ['sql', 'sql'],
]);

export function groupFor(segment: string | undefined): Group {
  const id = (segment && OLD_ROUTES.get(segment)) || segment;
  return GROUPS.find((g) => g.id === id) ?? (GROUPS[0] as Group);
}

/** The group page a resource is listed on (the first, for a model in two groups). */
export function resourceHref(r: Resource): string {
  const g = GROUPS.find((x) => r.capabilities.includes(x.capability)) ?? GROUPS.find((x) => x.kind === r.kind);
  return href('resources', g?.id ?? 'language');
}

export function connectionHref(id: string): string {
  return href('resources', 'connections', id);
}

/** A model resource's redacted settings, as far as the console reads them. */
export interface ModelSettings {
  connection?: string;
  provider?: 'bedrock' | 'http_fixture';
  region?: string | null;
  endpoint?: string | null;
  generate?: { model: string } | null;
  embed?: { model: string; version: string; dimensions: number } | null;
  decide?: { model: string; max_tokens?: number | null; output: DecideOutput } | null;
  pricing?: {
    input_micros_per_mtok: number;
    output_micros_per_mtok: number;
    cache_read_micros_per_mtok?: number | null;
    cache_write_micros_per_mtok?: number | null;
    reasoning_micros_per_mtok?: number | null;
  } | null;
  timeout_secs?: number | null;
}

export function modelSettings(r: Resource | undefined): ModelSettings {
  return r?.kind === 'model' ? ((r.config ?? {}) as ModelSettings) : {};
}

const INLINE: Record<string, string> = { bedrock: 'Amazon Bedrock', http_fixture: 'Test fixture' };

/** Who serves a resource, for the row and the provider filter. `connectionsFailed`: the
 * connection list did not load, so a connection's provider is not known yet. */
export function providerOf(r: Resource, connections: Map<string, Connection>, connectionsFailed = false): string {
  if (r.kind === 'sql') return ENGINES[engineOf(r)].label;
  if (r.kind === 'vector') {
    const id = r.config?.['connection'];
    if (typeof id !== 'string') return 'pgvector';
    const c = connections.get(id);
    if (c) return presetOf(c).label;
    return connectionsFailed ? 'Connections did not load' : 'Unknown connection';
  }
  const m = modelSettings(r);
  if (m.connection) {
    const c = connections.get(m.connection);
    if (c) return presetOf(c).label;
    return connectionsFailed ? 'Connections did not load' : 'Unknown connection';
  }
  return INLINE[m.provider ?? ''] ?? 'Unknown provider';
}
