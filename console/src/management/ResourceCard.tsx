/**
 * One resource in a catalog group: who serves it, its key facts (model, dimensions, pricing),
 * its credentials as `{ref, set}`, and the actions to revise, disable or enable it.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { credentialsOf, type Connection, type Corpus, type Resource } from '../lib/types.ts';
import { ActionStatus, Announce, Show } from '../components/State.tsx';
import { InlineConfirm } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ResourceForm } from './ResourceForm.tsx';
import { ModelResourceForm } from './ModelResourceForm.tsx';
import { SqlResourceForm } from './SqlResourceForm.tsx';
import { CorpusIngest } from './CorpusIngest.tsx';
import { connectionHref, modelSettings, providerOf, type Group } from './catalog.ts';
import { DEFAULT_MAX_TOKENS, outputSummary } from './decideContract.ts';

export function ResourceCard({
  resource: r,
  connections,
  connectionsFailed,
  group,
  onChange,
}: {
  resource: Resource;
  connections: Connection[];
  /** The connection list did not load. */
  connectionsFailed: boolean;
  group: Group;
  onChange: () => void;
}) {
  const [editing, setEditing] = useState(false);
  const [saved, setSaved] = useState('');
  const [toggle, runToggle] = useAction(
    (enabled: boolean) =>
      request<Resource>(`/admin/resources/${encodeURIComponent(r.id)}`, { method: 'PATCH', body: { enabled } }),
    onChange,
  );
  const done = (rev: number) => {
    setEditing(false);
    setSaved(`Saved revision ${rev}. New requests use it.`);
    onChange();
  };
  return (
    <article class="card" aria-labelledby={`res-${r.id}`}>
      <header class="card-head">
        <h3 id={`res-${r.id}`}>
          {r.display_name} <code class="dim">{r.id}</code>
        </h3>
        <span class={`badge ${r.enabled ? 'badge-ok' : 'badge-off'}`}>{r.enabled ? 'Enabled' : 'Disabled'}</span>
      </header>
      <dl class="facts">
        <Facts r={r} connections={connections} connectionsFailed={connectionsFailed} group={group} />
        <div>
          <dt>Revision</dt>
          <dd>{r.current_revision}</dd>
        </div>
        {credentialsOf(r).map(([name, c]) => (
          <div key={name}>
            <dt>{name === 'database_url' ? 'Database' : name === 'writer_database_url' ? 'Writer database' : name}</dt>
            <dd>
              <code>{c.ref}</code>{' '}
              <span class={`badge ${c.set ? 'badge-ok' : 'badge-bad'}`}>{c.set ? 'Resolves' : 'Does not resolve'}</span>
            </dd>
          </div>
        ))}
      </dl>
      {r.kind === 'vector' && (
        <Corpora
          resourceId={r.id}
          isPgvector={!r.config?.['connection']}
          hasWriter={credentialsOf(r).some(([k, c]) => k === 'writer_database_url' && c.set)}
        />
      )}
      <div class="form-actions">
        <button
          type="button"
          class="button button-small"
          aria-expanded={editing}
          aria-controls={`rev-${r.id}`}
          onClick={() => {
            setSaved('');
            setEditing(!editing);
          }}
        >
          {editing ? 'Close' : 'New revision'}
          <span class="visually-hidden"> of {r.display_name}</span>
        </button>
        {r.enabled ? (
          <InlineConfirm
            label={
              <>
                Disable<span class="visually-hidden"> {r.display_name}</span>
              </>
            }
            confirm="Disable"
            busy={toggle.status === 'pending'}
            onConfirm={() => void runToggle(false)}
          >
            New work is refused.
          </InlineConfirm>
        ) : (
          <button
            type="button"
            class="button button-small"
            disabled={toggle.status === 'pending'}
            onClick={() => void runToggle(true)}
          >
            Enable<span class="visually-hidden"> {r.display_name}</span>
          </button>
        )}
      </div>
      {!r.enabled && <p class="small">Disabled resources refuse new work. Requests already running keep their deadline.</p>}
      <ActionStatus state={toggle} pending="Saving" />
      <Announce text={saved} />
      {editing && (
        <div id={`rev-${r.id}`} class="card-form">
          <h4 class="card-form-title">New revision</h4>
          {r.kind === 'model' ? (
            <ModelResourceForm
              capability={group.capability}
              connections={connections}
              {...(connectionsFailed ? { retryConnections: onChange } : {})}
              existing={r}
              onDone={done}
              onCancel={() => setEditing(false)}
            />
          ) : r.kind === 'sql' ? (
            <SqlResourceForm existing={r} onDone={done} onCancel={() => setEditing(false)} />
          ) : (
            <ResourceForm kind={r.kind} existing={r} connections={connections} onDone={done} onCancel={() => setEditing(false)} />
          )}
        </div>
      )}
    </article>
  );
}

/** A price per million tokens, exact: list prices often have three or more decimals. */
const perMillion = (micros: number) => `$${micros / 1_000_000}`;

/** Who serves the resource and, for models, the facts an operator compares inside a group. */
function Facts({
  r,
  connections,
  connectionsFailed,
  group,
}: {
  r: Resource;
  connections: Connection[];
  connectionsFailed: boolean;
  group: Group;
}) {
  const m = modelSettings(r);
  const byId = new Map(connections.map((c) => [c.id, c]));
  const conn = m.connection ? byId.get(m.connection) : undefined;
  return (
    <>
      <div>
        <dt>{r.kind === 'sql' ? 'Engine' : 'Provider'}</dt>
        <dd>
          {providerOf(r, byId, connectionsFailed)}
          {m.connection && (
            <>
              {' '}
              via <a href={connectionHref(m.connection)}>{conn?.display_name ?? m.connection}</a>
              {conn && !conn.enabled && <span class="badge badge-off">Connection disabled</span>}
            </>
          )}
          {!m.connection && r.kind === 'model' && <span class="dim"> (inline settings)</span>}
        </dd>
      </div>
      {group.id === 'language' && m.generate && (
        <div>
          <dt>Model</dt>
          <dd>
            <code>{m.generate.model}</code>
          </dd>
        </div>
      )}
      {group.id === 'embedding' && m.embed && (
        <div>
          <dt>Model</dt>
          <dd>
            <code>{m.embed.model}</code> <span class="dim">{m.embed.version}</span> · {m.embed.dimensions} dimensions
          </dd>
        </div>
      )}
      {group.id === 'decision' && m.decide && (
        <>
          <div>
            <dt>Model</dt>
            <dd>
              <code>{m.decide.model}</code> · up to {m.decide.max_tokens ?? `${DEFAULT_MAX_TOKENS} (default)`} tokens
            </dd>
          </div>
          <div>
            <dt>Answers with</dt>
            <dd>{outputSummary(m.decide.output)}</dd>
          </div>
        </>
      )}
      {r.kind === 'model' && (
        <div>
          <dt>Pricing</dt>
          <dd>
            {m.pricing ? (
              [
                `${perMillion(m.pricing.input_micros_per_mtok)} in`,
                `${perMillion(m.pricing.output_micros_per_mtok)} out`,
                m.pricing.cache_read_micros_per_mtok != null
                  ? `${perMillion(m.pricing.cache_read_micros_per_mtok)} cache read`
                  : null,
                m.pricing.cache_write_micros_per_mtok != null
                  ? `${perMillion(m.pricing.cache_write_micros_per_mtok)} cache write`
                  : null,
                m.pricing.reasoning_micros_per_mtok != null
                  ? `${perMillion(m.pricing.reasoning_micros_per_mtok)} reasoning`
                  : null,
              ]
                .filter((p): p is string => p != null)
                .join(', ') + ' per million tokens'
            ) : (
              <span class="badge badge-bad">Not set</span>
            )}
          </dd>
        </div>
      )}
      <div>
        <dt>Operations</dt>
        <dd>{r.capabilities.length ? r.capabilities.map((c) => <code key={c}>{c} </code>) : 'None'}</dd>
      </div>
    </>
  );
}

function Corpora({
  resourceId,
  isPgvector,
  hasWriter,
}: {
  resourceId: string;
  isPgvector: boolean;
  hasWriter: boolean;
}) {
  const [list, reload] = useLoad(`corpora-${resourceId}`, (signal) =>
    request<{ items: Corpus[] }>(`/admin/resources/${encodeURIComponent(resourceId)}/corpora`, { signal }),
  );
  return (
    <details class="corpora">
      <summary>Corpora</summary>
      <Show load={list} label="Loading corpora" retry={reload}>
        {(page) => (
          <div class="stack">
            {page.items.length === 0 ? (
              <p class="dim">
                No corpora loaded. pgvector corpora can be ingested below or loaded offline; a store’s corpora are mapped in the
                resource settings.
              </p>
            ) : (
              <DataTable
                label={`Corpora in ${resourceId}`}
                rows={page.items}
                rowKey={(c) => c.id}
                columns={[
                  {
                    label: 'Corpus',
                    head: true,
                    wrap: true,
                    cell: (c) => (
                      <>
                        {c.title ?? c.id} {c.title && <code class="dim">{c.id}</code>}
                      </>
                    ),
                  },
                  {
                    label: 'Embedding model',
                    wrap: true,
                    cell: (c) => (
                      <>
                        <code>{c.embedding_model}</code> <span class="dim">{c.model_version}</span>
                      </>
                    ),
                  },
                  { label: 'Dimension', cell: (c) => String(c.dimension) },
                  {
                    label: 'Documents or collection',
                    cell: (c) => c.documents ?? (c.collection ? <code>{c.collection}</code> : ''),
                  },
                ]}
              />
            )}
            {isPgvector && (
              <CorpusIngest resourceId={resourceId} corpora={page.items} hasWriter={hasWriter} onChanged={reload} />
            )}
          </div>
        )}
      </Show>
    </details>
  );
}
