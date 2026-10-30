/**
 * Create a resource or a new revision of one. The server takes `{id, kind, display_name, config}`
 * or `{config, expected_revision}` and derives the operations from the config. The database
 * connection is a reference (`env:NAME` or `file:/path`) inside the config; the console never
 * receives a credential value, and a blank field on a revision keeps the current reference.
 * A search resource keeps its vectors in pgvector (a database reference and schema) or in a
 * vector store reached through a search connection, with its corpora mapped in the settings.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import { credentialsOf, type Connection, type Resource, type ResourceKind } from '../lib/types.ts';
import { ActionStatus } from '../components/State.tsx';
import { supports } from './connectionPresets.ts';

/** A secret reference: `env:NAME` or `file:/path`, never the value. */
export const REF = /^(env:[A-Za-z_][A-Za-z0-9_]*|file:\/\S+)$/;
const NEEDS_DB: Record<ResourceKind, boolean> = { sql: true, vector: true, model: false };

/** The stored config with each `{ref, set}` view turned back into its reference string. */
function editableConfig(r: Resource | undefined): Record<string, unknown> {
  const out: Record<string, unknown> = { ...r?.config };
  if (r) for (const [k, c] of credentialsOf(r)) out[k] = c.ref;
  delete out['database_url'];
  delete out['connection'];
  return out;
}

/** Stores whose corpora need `vector_field`; Qdrant and Weaviate take it only for a named vector. */
const NEEDS_VECTOR_FIELD: ReadonlySet<string> = new Set(['opensearch', 'elasticsearch', 'milvus', 'redis']);
/** A placeholder collection per store where the generic name would not save. */
const COLLECTION: Partial<Record<string, string>> = {
  chroma: '00000000-0000-0000-0000-000000000000',
  pinecone: '__default__',
  weaviate: 'Handbook',
};

/** A starting corpus mapping for a new store resource on `protocol`, shaped so it passes that
 * store's save rules; docs/SEARCH.md describes each field. */
function storeTemplate(protocol: string | undefined): Record<string, unknown> {
  const fields: Record<string, string> = { document: 'doc_id', text: 'text', title: 'title', source: 'url' };
  // Chroma returns its stored document as the text.
  if (protocol === 'chroma') delete fields['text'];
  return {
    corpora: [
      {
        id: 'handbook',
        title: 'Handbook',
        collection: (protocol && COLLECTION[protocol]) ?? 'handbook',
        ...(protocol && NEEDS_VECTOR_FIELD.has(protocol) ? { vector_field: 'embedding' } : {}),
        embedding_resource: 'embedding-model',
        embedding_model: 'model-name',
        model_version: '1',
        dimension: 1024,
        fields,
        visibility: { field: { name: 'visibility', public: 'corpus' } },
        metadata: [{ name: 'year', type: 'number' }],
      },
    ],
  };
}

type Store = 'pgvector' | 'connection';
const NO_CONNECTIONS: Connection[] = [];

export function ResourceForm({
  kind,
  existing,
  connections = NO_CONNECTIONS,
  onDone,
  onCancel,
}: {
  kind: ResourceKind;
  existing?: Resource;
  /** Search connections a vector resource may use. */
  connections?: Connection[];
  onDone: (revision: number) => void;
  onCancel?: () => void;
}) {
  const [problem, setProblem] = useState('');
  const storedConnection = typeof existing?.config?.['connection'] === 'string' ? existing.config['connection'] : '';
  const [store, setStore] = useState<Store>(storedConnection ? 'connection' : 'pgvector');
  const stores = connections.filter((c) => supports(c, 'search.query'));
  const [connId, setConnId] = useState(storedConnection);
  const protocol = stores.find((c) => c.id === connId)?.protocol;
  const needsDb = NEEDS_DB[kind] && (kind !== 'vector' || store === 'pgvector');
  const usesStore = kind === 'vector' && store === 'connection';
  const [state, run] = useAction(
    (body: Record<string, unknown>) => {
      const path = existing ? `/admin/resources/${encodeURIComponent(existing.id)}/revisions` : '/admin/resources';
      return request<Resource>(path, { method: 'POST', body });
    },
    (r) => onDone(r.current_revision),
  );
  const formId = existing ? `rev-${existing.id}` : `new-${kind}`;
  const current = existing ? credentialsOf(existing).find(([k]) => k === 'database_url')?.[1] : undefined;

  const submit = (form: HTMLFormElement) => {
    const f = new FormData(form);
    let config: unknown;
    try {
      config = JSON.parse(String(f.get('config') || '{}'));
    } catch {
      setProblem('Settings must be valid JSON.');
      return;
    }
    if (!config || typeof config !== 'object' || Array.isArray(config)) {
      setProblem('Settings must be a JSON object.');
      return;
    }
    const cfg = config as Record<string, unknown>;
    if (usesStore) {
      const id = String(f.get('connection') ?? '');
      if (!id) {
        setProblem('Choose a search connection.');
        return;
      }
      cfg['connection'] = id;
      delete cfg['database_url'];
    } else if (needsDb) {
      const v = String(f.get('database_url') ?? '').trim();
      if (v && !REF.test(v)) {
        setProblem('The database connection must be a reference such as env:NAME or file:/run/secrets/name, not a value.');
        return;
      }
      if (v) cfg['database_url'] = v;
      else if (current) cfg['database_url'] = current.ref;
      else {
        setProblem('The database connection needs a reference.');
        return;
      }
    }
    setProblem('');
    void run(
      existing
        ? { config: cfg, expected_revision: existing.current_revision }
        : { id: f.get('id'), kind, display_name: f.get('display_name'), config: cfg },
    );
  };

  return (
    <form
      class="form"
      aria-describedby={problem ? `${formId}-problem` : undefined}
      onSubmit={(e) => {
        e.preventDefault();
        submit(e.currentTarget);
      }}
    >
      {!existing && (
        <div class="form-row">
          <label class="field">
            <span>Resource ID</span>
            <input name="id" required pattern="[a-z][a-z0-9\-]{1,39}" autocomplete="off" spellcheck={false} />
          </label>
          <label class="field">
            <span>Name</span>
            <input name="display_name" required autocomplete="off" />
          </label>
        </div>
      )}
      {kind === 'vector' && (
        <fieldset class="field">
          <legend>Where the vectors live</legend>
          <label>
            <input type="radio" name="store" checked={store === 'pgvector'} onChange={() => setStore('pgvector')} /> pgvector in a
            PostgreSQL database, loaded by the middleware
          </label>
          <label>
            <input type="radio" name="store" checked={store === 'connection'} onChange={() => setStore('connection')} /> A vector
            store through a search connection (Qdrant, OpenSearch, Elasticsearch, Chroma, Weaviate, Milvus, Pinecone, Redis)
          </label>
        </fieldset>
      )}
      {usesStore && (
        <label class="field">
          <span>Search connection</span>
          <select name="connection" required value={connId} onChange={(e) => setConnId(e.currentTarget.value)}>
            <option value="">Choose a connection</option>
            {stores.map((c) => (
              <option key={c.id} value={c.id}>
                {c.display_name} ({c.protocol}){c.enabled ? '' : ', disabled'}
              </option>
            ))}
            {storedConnection && !stores.some((c) => c.id === storedConnection) && (
              <option value={storedConnection}>{storedConnection} (saved; not in the loaded connections)</option>
            )}
          </select>
          <small>
            {stores.length === 0
              ? 'No search connections yet. Add one under Connections first.'
              : 'The store’s endpoint and key live on the connection. Each corpus below maps onto one of its collections or indexes.'}
          </small>
        </label>
      )}
      {needsDb && (
        <label class="field">
          <span>Database connection{existing ? ' (optional)' : ''}</span>
          <input
            name="database_url"
            type="text"
            autocomplete="off"
            spellcheck={false}
            placeholder="env:NAME or file:/run/secrets/name"
            required={!existing}
          />
          <small>
            A reference the server resolves, never the secret itself.
            {current && (
              <>
                {' '}
                Current: <code>{current.ref}</code> ({current.set ? 'resolves' : 'does not resolve'}). Leave blank to keep it.
              </>
            )}
          </small>
        </label>
      )}
      <label class="field">
        <span>Settings (JSON)</span>
        <textarea
          key={usesStore && !existing ? `store-${protocol ?? ''}` : 'plain'}
          name="config"
          rows={usesStore ? 16 : 8}
          spellcheck={false}
          defaultValue={JSON.stringify(usesStore && !existing ? storeTemplate(protocol) : editableConfig(existing), null, 2)}
        />
        <small>
          {usesStore
            ? `Each corpus names its collection or index, the embedding resource and model its vectors were made with, the fields that hold the document id, text, title and source, where visibility is stored, and the metadata apps may filter on.${protocol === 'chroma' ? ' A Chroma collection is its id: replace the zero UUID with yours.' : ''}${protocol === 'pinecone' ? ' A Pinecone collection is a namespace; __default__ is the default one.' : ''} Saving creates a new revision.`
            : 'Limits, timeouts, model names and named operations. The server works out which operations the resource offers from these settings. Saving creates a new revision; requests record the revision they used.'}
        </small>
      </label>
      {problem && (
        <p id={`${formId}-problem`} class="field-error" role="alert">
          {problem}
        </p>
      )}
      <ActionStatus state={state} pending="Saving" success={(r) => <p>Saved revision {r.current_revision}.</p>} />
      <div class="form-actions">
        <button type="submit" class="button button-primary" disabled={state.status === 'pending'}>
          {existing ? 'Save revision' : 'Add resource'}
        </button>
        {onCancel && (
          <button type="button" class="button" onClick={onCancel}>
            Cancel
          </button>
        )}
      </div>
    </form>
  );
}
