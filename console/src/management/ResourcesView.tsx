import { useState } from 'preact/hooks';
import { request, type Page as ListPage } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { Corpus, Resource, ResourceKind } from '../lib/types.ts';
import { Page, Section, SubNav } from '../components/Page.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { Dialog } from '../components/Dialog.tsx';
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
  const [list, reload] = useLoad(`resources-${kind}`, (signal) =>
    request<ListPage<Resource>>('/admin/resources', { signal, query: { kind, limit: 200 } }),
  );
  return (
    <>
      <Section title="Registered">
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
      <Section title="Add a resource">
        <ResourceForm kind={kind} onDone={reload} />
      </Section>
    </>
  );
}

function ResourceCard({ resource: r, onChange }: { resource: Resource; onChange: () => void }) {
  const [editing, setEditing] = useState(false);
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
        {r.credentials &&
          Object.entries(r.credentials).map(([name, c]) => (
            <div key={name}>
              <dt>Credential {name}</dt>
              <dd>
                <code>{c.ref}</code>{' '}
                <span class={`badge ${c.set ? 'badge-ok' : 'badge-bad'}`}>{c.set ? 'Resolves' : 'Missing'}</span>
              </dd>
            </div>
          ))}
      </dl>
      {r.kind === 'vector' && <Corpora resourceId={r.id} />}
      <div class="form-actions">
        <button type="button" class="button button-small" onClick={() => setEditing(true)}>
          New revision
        </button>
        <button
          type="button"
          class="button button-small"
          disabled={toggle.status === 'pending'}
          onClick={() => void runToggle(!r.enabled)}
        >
          {r.enabled ? 'Disable' : 'Enable'}
        </button>
      </div>
      {!r.enabled && <p class="small">Disabled resources refuse new work. Requests already running keep their deadline.</p>}
      <ActionStatus state={toggle} pending="Saving" />
      <Dialog open={editing} title={`New revision of ${r.id}`} onClose={() => setEditing(false)}>
        <ResourceForm
          kind={r.kind}
          existing={r}
          onDone={() => {
            setEditing(false);
            onChange();
          }}
          onCancel={() => setEditing(false)}
        />
      </Dialog>
    </article>
  );
}

function Corpora({ resourceId }: { resourceId: string }) {
  const [list] = useLoad(`corpora-${resourceId}`, (signal) =>
    request<ListPage<Corpus>>(`/admin/resources/${encodeURIComponent(resourceId)}/corpora`, { signal }),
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
                        {c.name ?? c.id} {c.name && <code class="dim">{c.id}</code>}
                      </th>
                      <td>
                        <code>{c.embedding_model}</code> <span class="dim">{c.model_version}</span>
                      </td>
                      <td>{c.dimension}</td>
                      <td>{c.document_count ?? ''}</td>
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
