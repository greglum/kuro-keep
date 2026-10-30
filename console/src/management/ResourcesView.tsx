import { useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { credentialsOf, type Corpus, type Resource, type ResourceKind } from '../lib/types.ts';
import { Page, Section, SubNav } from '../components/Page.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';
import { InlineConfirm } from '../components/Controls.tsx';
import { ResourceForm } from './ResourceForm.tsx';

const KINDS: { id: ResourceKind; label: string; intro: string }[] = [
  { id: 'sql', label: 'SQL', intro: 'Named, typed, read-only queries against approved views.' },
  { id: 'vector', label: 'Vector', intro: 'Corpora loaded offline, searched with server-side scope filters.' },
  { id: 'model', label: 'Model', intro: 'Text generation and embeddings, admitted against each app’s allowance.' },
];

export function ResourcesView({ route }: { route: string[] }) {
  const kind = KINDS.find((k) => k.id === route[0]) ?? KINDS[0];
  if (!kind) return null;
  return (
    <Page title={`${kind.label} resources`} intro={<p>{kind.intro}</p>}>
      <SubNav
        label="Resource kinds"
        base="resources"
        current={kind.id}
        items={KINDS.map((k) => ({ id: k.id, label: k.label }))}
      />
      <KindList key={kind.id} kind={kind.id} />
    </Page>
  );
}

function KindList({ kind }: { kind: ResourceKind }) {
  const [list, reload] = useLoad(`resources-${kind}`, (signal) => requestAll<Resource>('/admin/resources', { signal }));
  return (
    <>
      <Section title="Registered" panel={false}>
        <Show load={list} label="Loading resources">
          {(page) => {
            const items = page.items.filter((r) => r.kind === kind);
            return items.length === 0 ? (
              <Empty>
                <p>No {kind.toUpperCase()} resources yet. Add one below.</p>
              </Empty>
            ) : (
              <ul class="cards">
                {items.map((r) => (
                  <li key={r.id}>
                    <ResourceCard resource={r} onChange={reload} />
                  </li>
                ))}
              </ul>
            );
          }}
        </Show>
      </Section>
      <details class="disclosure">
        <summary>Add a {kind.toUpperCase()} resource</summary>
        <ResourceForm kind={kind} onDone={reload} />
      </details>
    </>
  );
}

function ResourceCard({ resource: r, onChange }: { resource: Resource; onChange: () => void }) {
  const [editing, setEditing] = useState(false);
  const [saved, setSaved] = useState('');
  const [toggle, runToggle] = useAction(
    (enabled: boolean) =>
      request<Resource>(`/admin/resources/${encodeURIComponent(r.id)}`, { method: 'PATCH', body: { enabled } }),
    onChange,
  );
  return (
    <article class="card" aria-labelledby={`res-${r.id}`}>
      <header class="card-head">
        <h3 id={`res-${r.id}`}>
          {r.display_name} <code class="dim">{r.id}</code>
        </h3>
        <span class={`badge ${r.enabled ? 'badge-ok' : 'badge-off'}`}>{r.enabled ? 'Enabled' : 'Disabled'}</span>
      </header>
      <dl class="facts">
        <div>
          <dt>Revision</dt>
          <dd>{r.current_revision}</dd>
        </div>
        <div>
          <dt>Operations</dt>
          <dd>{r.capabilities.length ? r.capabilities.map((c) => <code key={c}>{c} </code>) : 'None'}</dd>
        </div>
        {credentialsOf(r).map(([name, c]) => (
          <div key={name}>
            <dt>{name === 'database_url' ? 'Database' : name}</dt>
            <dd>
              <code>{c.ref}</code>{' '}
              <span class={`badge ${c.set ? 'badge-ok' : 'badge-bad'}`}>{c.set ? 'Resolves' : 'Does not resolve'}</span>
            </dd>
          </div>
        ))}
      </dl>
      {r.kind === 'vector' && <Corpora resourceId={r.id} />}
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
          <ResourceForm
            kind={r.kind}
            existing={r}
            onDone={(rev) => {
              setEditing(false);
              setSaved(`Saved revision ${rev}. New requests use it.`);
              onChange();
            }}
            onCancel={() => setEditing(false)}
          />
        </div>
      )}
    </article>
  );
}

function Corpora({ resourceId }: { resourceId: string }) {
  const [list] = useLoad(`corpora-${resourceId}`, (signal) =>
    request<{ items: Corpus[] }>(`/admin/resources/${encodeURIComponent(resourceId)}/corpora`, { signal }),
  );
  return (
    <details class="corpora">
      <summary>Corpora</summary>
      <Show load={list} label="Loading corpora">
        {(page) =>
          page.items.length === 0 ? (
            <p class="dim">No corpora loaded. Corpora are loaded offline, not from the console.</p>
          ) : (
            <div class="table-wrap" role="region" aria-label={`Corpora in ${resourceId}`} tabIndex={0}>
              <table>
                <thead>
                  <tr>
                    <th scope="col">Corpus</th>
                    <th scope="col">Embedding model</th>
                    <th scope="col">Dimension</th>
                    <th scope="col">Documents</th>
                  </tr>
                </thead>
                <tbody>
                  {page.items.map((c) => (
                    <tr key={c.id}>
                      <th scope="row">
                        {c.title ?? c.id} {c.title && <code class="dim">{c.id}</code>}
                      </th>
                      <td>
                        <code>{c.embedding_model}</code> <span class="dim">{c.model_version}</span>
                      </td>
                      <td>{c.dimension}</td>
                      <td>{c.documents ?? ''}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )
        }
      </Show>
    </details>
  );
}
