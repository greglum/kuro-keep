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
import { ActionStatus, FieldError, fieldError, fieldProps } from '../components/State.tsx';
import { supports } from './connectionPresets.ts';
import { SubmitButton } from '../components/Controls.tsx';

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
  bedrock_kb: 'KB12345678',
  vertex_ai_search: 'default_search',
};
const MANAGED: ReadonlySet<string> = new Set(['azure_ai_search', 'bedrock_kb', 'vertex_ai_search']);

/** A starting corpus mapping for a new store resource on `protocol`, shaped so it passes that
 * store's save rules; docs/SEARCH.md describes each field. */
function storeTemplate(protocol: string | undefined): Record<string, unknown> {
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
  const templateFor = (p: string | undefined) => JSON.stringify(storeTemplate(p), null, 2);
  const initial = JSON.stringify(usesStore && !existing ? storeTemplate(protocol) : editableConfig(existing), null, 2);
  // The settings text and the template it last showed: a new store resource follows the chosen
  // connection's template until the operator types, and typed settings are never replaced
  // silently (the operator is offered the new template instead).
  const [configText, setConfigText] = useState(initial);
  const [shown, setShown] = useState<{ text: string; store: Store; protocol: string | undefined }>({
    text: initial,
    store,
    protocol,
  });
  const show = (text: string, nextStore: Store, p: string | undefined) => {
    setConfigText(text);
    setShown({ text, store: nextStore, protocol: p });
  };
  // Offered only when the operator's typed settings were kept across a change of store or
  // connection.
  const offerTemplate =
    usesStore && !existing && configText !== shown.text && (shown.store !== store || shown.protocol !== protocol);
  const followTemplate = (nextStore: Store, nextConn: string) => {
    if (existing || kind !== 'vector') return;
    const p = stores.find((c) => c.id === nextConn)?.protocol;
    const next = nextStore === 'connection' ? templateFor(p) : JSON.stringify(editableConfig(undefined), null, 2);
    if (configText === shown.text) show(next, nextStore, p);
  };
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
      // Mirrors the server's range (search/managed/mod.rs); the server still checks every save.
      const price = cfg['micros_per_query'];
      if (MANAGED.has(protocol ?? '') && !(Number.isInteger(price) && (price as number) >= 0 && (price as number) <= 1_000_000)) {
        setProblem(
          'Set micros_per_query to a whole number from 0 to 1000000: the reviewed price of one query in millionths of a dollar.',
        );
        return;
      }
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
            <input
              name="id"
              required
              pattern="[a-z][a-z0-9\-]{1,39}"
              autocomplete="off"
              spellcheck={false}
              {...fieldProps(fieldError(state, 'id'), `${formId}-id-error`)}
            />
            <FieldError id={`${formId}-id-error`} message={fieldError(state, 'id')} />
          </label>
          <label class="field">
            <span>Name</span>
            <input name="display_name" required autocomplete="off" />
          </label>
        </div>
      )}
      {kind === 'vector' && (
        <fieldset class="field">
          <legend>Where the search runs</legend>
          <label class="check">
            <input
              type="radio"
              name="store"
              checked={store === 'pgvector'}
              onChange={() => {
                setStore('pgvector');
                followTemplate('pgvector', connId);
              }}
            />{' '}
            pgvector in a PostgreSQL database, loaded by the middleware
          </label>
          <label class="check">
            <input
              type="radio"
              name="store"
              checked={store === 'connection'}
              onChange={() => {
                setStore('connection');
                followTemplate('connection', connId);
              }}
            />{' '}
            A search connection to a vector store or managed retrieval service
          </label>
        </fieldset>
      )}
      {usesStore && (
        <label class="field">
          <span>Search connection</span>
          <select
            name="connection"
            required
            value={connId}
            onChange={(e) => {
              const next = e.currentTarget.value;
              setConnId(next);
              followTemplate(store, next);
            }}
          >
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
              : 'The endpoint and credentials live on the connection. Each corpus below maps onto a collection, index or retrieval configuration.'}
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
          name="config"
          rows={usesStore ? 16 : 8}
          spellcheck={false}
          value={configText}
          onInput={(e) => setConfigText((e.currentTarget as HTMLTextAreaElement).value)}
        />
        <small>
          {usesStore
            ? MANAGED.has(protocol ?? '')
              ? 'The service runs the search and returns ranked results. Map the document and visibility metadata, and set micros_per_query to a reviewed upper bound for every billed query operation. Use 0 only when no per-query charge applies; the initial null must be replaced before saving. Do not add embedding-model fields. Saving creates a new revision.'
              : `Each corpus names its collection or index, the embedding resource and model its vectors were made with, the fields that hold the document id, text, title and source, where visibility is stored, and the metadata apps may filter on.${protocol === 'chroma' ? ' A Chroma collection is its id: replace the zero UUID with yours.' : ''}${protocol === 'pinecone' ? ' A Pinecone collection is a namespace; __default__ is the default one.' : ''} Saving creates a new revision.`
            : 'Limits, timeouts, model names and named operations. The server works out which operations the resource offers from these settings. Saving creates a new revision; requests record the revision they used.'}
        </small>
      </label>
      {offerTemplate && (
        <p class="small">
          Your typed settings are kept.{' '}
          <button
            type="button"
            class="button button-small button-quiet"
            onClick={() => show(templateFor(protocol), store, protocol)}
          >
            Replace them with the {protocol ?? 'store'} template
          </button>
        </p>
      )}
      {problem && (
        <p id={`${formId}-problem`} class="field-error" role="alert">
          {problem}
        </p>
      )}
      <ActionStatus
        state={state}
        inline={existing ? [] : ['id']}
        pending="Saving"
        success={(r) => <p>Saved revision {r.current_revision}.</p>}
      />
      <div class="form-actions">
        <SubmitButton busy={state.status === 'pending'}>{existing ? 'Save revision' : 'Add resource'}</SubmitButton>
        {onCancel && (
          <button type="button" class="button" onClick={onCancel}>
            Cancel
          </button>
        )}
      </div>
    </form>
  );
}
