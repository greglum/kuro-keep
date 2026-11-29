/**
 * A resource's settings as the resource forms send them: the starting corpus mapping for a store,
 * the database reference, and the checks that run before a save. The server still checks every
 * save, and its refusal shows as is.
 */

/**
 * A database reference: `env:KUROKEEP_<NAME>` (or legacy `env:KUROGATE_<NAME>` / `env:MW_<NAME>`)
 * or `file:/path`, never the value. The server also limits files to /run/secrets and the connection
 * secrets directory (docs/SQL.md).
 */
export const REF = /^(env:(?:KUROKEEP|KUROGATE|MW)_[A-Za-z0-9_]+|file:\/\S+)$/;
/** Stores whose corpora need `vector_field`; Qdrant and Weaviate take it only for a named vector. */
const NEEDS_VECTOR_FIELD: ReadonlySet<string> = new Set(['opensearch', 'elasticsearch', 'milvus', 'redis']);
/** A placeholder collection per store where the generic name would not save. */
const COLLECTION: Partial<Record<string, string>> = {
  chroma: '00000000-0000-0000-0000-000000000000',
  pinecone: '__default__',
  weaviate: 'Handbook',
  bedrock_kb: 'KB12345678',
  vertex_ai_search: 'default_search',
};
export const MANAGED: ReadonlySet<string> = new Set(['azure_ai_search', 'bedrock_kb', 'vertex_ai_search']);

/** A starting corpus mapping for a new store resource on `protocol`, shaped so it passes that
 * store's save rules; docs/SEARCH.md describes each field. */
export function storeTemplate(protocol: string | undefined): Record<string, unknown> {
  const fields: Record<string, string> = { document: 'doc_id', text: 'text', title: 'title', source: 'url' };
  const managed = MANAGED.has(protocol ?? '');
  // These services return chunk text separately from mapped metadata.
  if (protocol === 'chroma' || protocol === 'bedrock_kb' || protocol === 'vertex_ai_search') delete fields['text'];
  return {
    ...(managed ? { micros_per_query: null } : {}),
    corpora: [
      {
        id: 'handbook',
        title: 'Handbook',
        collection: (protocol && COLLECTION[protocol]) ?? 'handbook',
        ...(protocol && NEEDS_VECTOR_FIELD.has(protocol) ? { vector_field: 'embedding' } : {}),
        ...(!managed
          ? { embedding_resource: 'embedding-model', embedding_model: 'model-name', model_version: '1', dimension: 1024 }
          : {}),
        fields,
        visibility: { field: { name: 'visibility', public: 'corpus' } },
        metadata: [{ name: 'year', type: 'number' }],
      },
    ],
  };
}

/** Put the database reference into `config`: the typed one, else the current one. '' once it is set. */
export function withDatabaseRef(config: Record<string, unknown>, typed: string, currentRef: string | undefined): string {
  const v = typed.trim();
  if (v && !REF.test(v))
    return 'The database connection must be a reference such as env:KUROKEEP_<NAME> (legacy env:KUROGATE_<NAME> and env:MW_<NAME> also work) or file:/run/secrets/name, not a value.';
  if (v) config['database_url'] = v;
  else if (currentRef) config['database_url'] = currentRef;
  else return 'The database connection needs a reference.';
  return '';
}

export interface ResourceInput {
  configText: string;
  /** Set when a search resource uses a store connection: the chosen ID ('' for none) and its protocol. */
  store: { connection: string; protocol: string | undefined } | null;
  /** The resource keeps its data in a database it needs a reference to. */
  needsDb: boolean;
  databaseUrl: string;
  currentRef: string | undefined;
  /** Optional pgvector writer credential reference for runtime ingestion. */
  writerDatabaseUrl?: string;
  currentWriterRef?: string | undefined;
  clearWriterRef?: boolean;
}

/** The config to save from the generic resource form, or the first problem with it. */
export function resourceConfig(input: ResourceInput): { config: Record<string, unknown> } | { problem: string } {
  let config: unknown;
  try {
    config = JSON.parse(input.configText);
  } catch {
    return { problem: 'Settings must be valid JSON.' };
  }
  if (!config || typeof config !== 'object' || Array.isArray(config)) return { problem: 'Settings must be a JSON object.' };
  const cfg = config as Record<string, unknown>;
  if (input.store) {
    if (!input.store.connection) return { problem: 'Choose a search connection.' };
    cfg['connection'] = input.store.connection;
    delete cfg['database_url'];
    delete cfg['writer_database_url'];
    // Mirrors the server's range (search/managed/mod.rs); the server still checks every save.
    const price = cfg['micros_per_query'];
    const priced = Number.isInteger(price) && (price as number) >= 0 && (price as number) <= 1_000_000;
    if (MANAGED.has(input.store.protocol ?? '') && !priced)
      return {
        problem: 'Set micros_per_query to a whole number from 0 to 1000000: the reviewed price of one query in millionths of a dollar.',
      };
  } else if (input.needsDb) {
    const problem = withDatabaseRef(cfg, input.databaseUrl, input.currentRef);
    if (problem) return { problem };
    const writer = (input.writerDatabaseUrl ?? '').trim();
    if (writer && !REF.test(writer)) {
      return {
        problem:
          'The writer database connection must be a reference such as env:KUROKEEP_<NAME> (legacy env:KUROGATE_<NAME> and env:MW_<NAME> also work) or file:/run/secrets/name, not a value.',
      };
    }
    if (writer) cfg['writer_database_url'] = writer;
    else if (!input.clearWriterRef && input.currentWriterRef) cfg['writer_database_url'] = input.currentWriterRef;
    else delete cfg['writer_database_url'];
  }
  return { config: cfg };
}
