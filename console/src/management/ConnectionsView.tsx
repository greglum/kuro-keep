/**
 * Connections at `#/resources/connections[/id]`: how resources reach a provider. The list
 * shows each connection's provider, endpoint and key reference; a connection's page shows its
 * settings, edits them, turns it on or off, and lists the resources that use it. Keys appear
 * only as `{ref, set}`.
 */
import type { ComponentChildren } from 'preact';
import { useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { useAction, useLoad, useLoadAll } from '../lib/hooks.ts';
import { href, navigate } from '../lib/router.ts';
import type { Connection, ConnectionTestResponse, Resource } from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { InlineConfirm, StatusBadge } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';
import { ConnectionForm } from './ConnectionForm.tsx';
import { AUTH_LABELS, presetOf } from './connectionPresets.ts';
import { connectionHref, resourceHref } from './catalog.ts';

export function ConnectionsView({ id, nav }: { id: string | undefined; nav: ComponentChildren }) {
  return id ? <ConnectionDetail key={id} id={id} /> : <ConnectionList nav={nav} />;
}

const endpoint = (c: Connection) => c.base_url ?? (presetOf(c).regionEndpoint ? c.region : undefined);

function KeyRef({ c }: { c: Connection }) {
  if (presetOf(c).regionEndpoint) return <span>Server host role</span>;
  const s = c.auth.secret;
  if (c.auth.kind === 'none' || !s) return <span class="dim">No key</span>;
  return (
    <>
      <code>{s.ref}</code>{' '}
      <span class={`badge ${s.set ? 'badge-ok' : 'badge-bad'}`}>{s.set ? 'Resolves' : 'Does not resolve'}</span>
    </>
  );
}

function ConnectionList({ nav }: { nav: ComponentChildren }) {
  const [list, reload] = useLoadAll<Connection>('connections', '/admin/connections');
  return (
    <Page
      title="Connections"
      intro={<p>How resources reach a provider: endpoint or region, and where the server reads the key.</p>}
    >
      {nav}
      <Section title="Registered" panel={false}>
        <Show load={list} label="Loading connections" retry={reload}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No connections yet. Add one below, then point a resource at it.</p>
              </Empty>
            ) : (
              <DataTable
                label="Connections table"
                rows={page.items}
                rowKey={(c) => c.id}
                columns={[
                  {
                    label: 'Connection',
                    head: true,
                    cell: (c) => (
                      <>
                        <a href={connectionHref(c.id)}>{c.display_name}</a> <code class="dim">{c.id}</code>
                      </>
                    ),
                  },
                  { label: 'Provider', cell: (c) => presetOf(c).label },
                  { label: 'Endpoint', cell: (c) => <code>{endpoint(c) ?? ''}</code> },
                  { label: 'Key', cell: (c) => <KeyRef c={c} /> },
                  { label: 'Status', cell: (c) => <StatusBadge enabled={c.enabled} /> },
                ]}
              />
            )
          }
        </Show>
      </Section>
      <details class="disclosure">
        <summary>Add a connection</summary>
        <ConnectionForm onDone={(c) => navigate('resources', 'connections', c.id)} />
      </details>
    </Page>
  );
}

interface Detail {
  connection: Connection | undefined;
  resources: Resource[];
}

function ConnectionDetail({ id }: { id: string }) {
  const [detail, reload] = useLoad(`connection-${id}`, async (signal) => {
    const [c, r] = await Promise.all([
      requestAll<Connection>('/admin/connections', { signal }),
      requestAll<Resource>('/admin/resources', { signal }),
    ]);
    const connection = c.data.items.find((x) => x.id === id);
    const resources = r.data.items.filter((x) => x.config?.['connection'] === id);
    return { data: { connection, resources } as Detail, requestId: c.requestId };
  });
  const back = { href: href('resources', 'connections'), label: 'Connections' };
  if (detail.status !== 'ok')
    return (
      <Page title="Connection" back={back}>
        <Show load={detail} label="Loading the connection" retry={reload}>
          {() => null}
        </Show>
      </Page>
    );
  const { connection: c, resources } = detail.data;
  if (!c)
    return (
      <Page title="Connection not found" back={back}>
        <Empty>
          <p>
            No connection has the ID <code>{id}</code>.
          </p>
        </Empty>
      </Page>
    );
  return (
    <Page title={c.display_name} back={back} intro={<p>{presetOf(c).hint}</p>}>
      <ConnectionPanel c={c} onChange={reload} />
      <Section title="Resources using it" panel={false}>
        {resources.length === 0 ? (
          <Empty>
            <p>
              No resources use this connection yet. Choose it when you add{' '}
              {presetOf(c).search ? 'a search resource' : 'a model resource'}.
            </p>
          </Empty>
        ) : (
          <ul class="rows rows-panel">
            {resources.map((r) => (
              <li key={r.id}>
                <a class="row-main" href={resourceHref(r)}>
                  <span class="row-title">{r.display_name}</span>
                  <span class="row-sub">
                    {r.id} · {r.capabilities.join(', ')} · {r.enabled ? 'enabled' : 'disabled'}
                  </span>
                </a>
              </li>
            ))}
          </ul>
        )}
      </Section>
    </Page>
  );
}

function ConnectionPanel({ c, onChange }: { c: Connection; onChange: () => void }) {
  const [editing, setEditing] = useState(false);
  const [saved, setSaved] = useState('');
  const [toggle, runToggle] = useAction(
    (enabled: boolean) =>
      request<Connection>(`/admin/connections/${encodeURIComponent(c.id)}`, { method: 'PATCH', body: { enabled } }),
    (next) => {
      setSaved(next.enabled ? 'Enabled. New requests can use it.' : 'Disabled. Resources on it refuse new work.');
      onChange();
    },
  );
  const [test, runTest, resetTest] = useAction(() =>
    request<ConnectionTestResponse>(`/admin/connections/${encodeURIComponent(c.id)}/test`, { method: 'POST' }),
  );
  const spec = presetOf(c);
  return (
    <Section title="Settings">
      <dl class="facts">
        <div>
          <dt>Provider</dt>
          <dd>
            {spec.label} <code class="dim">{c.id}</code>
          </dd>
        </div>
        <div>
          <dt>{spec.regionEndpoint && !c.base_url ? 'Region' : 'Base URL'}</dt>
          <dd>
            <code>{endpoint(c) ?? ''}</code>
          </dd>
        </div>
        {c.api_version && (
          <div>
            <dt>API version</dt>
            <dd>
              <code>{c.api_version}</code>
            </dd>
          </div>
        )}
        {spec.regionEndpoint && c.base_url && (
          <div>
            <dt>Region</dt>
            <dd>
              <code>{c.region}</code>
            </dd>
          </div>
        )}
        {spec.regionEndpoint && (
          <div>
            <dt>Credentials</dt>
            <dd>Server host role</dd>
          </div>
        )}
        {!spec.regionEndpoint && (
          <div>
            <dt>Key</dt>
            <dd>
              {c.auth.kind === 'none' ? null : <span>{AUTH_LABELS[c.auth.kind]}: </span>}
              <KeyRef c={c} />
              {c.auth.kind === 'api_key_header' && c.auth.header && (
                <span class="dim">
                  {' '}
                  in <code>{c.auth.header}</code>
                </span>
              )}
            </dd>
          </div>
        )}
        {(!spec.regionEndpoint || c.base_url) && (
          <div>
            <dt>Network</dt>
            <dd>{c.allow_private_network ? 'Private addresses allowed' : 'Public https only'}</dd>
          </div>
        )}
        <div>
          <dt>Status</dt>
          <dd>
            <StatusBadge enabled={c.enabled} />
          </dd>
        </div>
      </dl>
      <div class="form-actions">
        <button
          type="button"
          class="button button-small"
          aria-disabled={test.status === 'pending' || undefined}
          onClick={() => void runTest()}
        >
          Test connection
        </button>
        <button
          type="button"
          class="button button-small"
          aria-expanded={editing}
          aria-controls={`conn-form-${c.id}`}
          onClick={() => {
            setSaved('');
            setEditing(!editing);
          }}
        >
          {editing ? 'Close' : 'Edit'}
          <span class="visually-hidden"> {c.display_name}</span>
        </button>
        {c.enabled ? (
          <InlineConfirm
            label={
              <>
                Disable<span class="visually-hidden"> {c.display_name}</span>
              </>
            }
            confirm="Disable"
            busy={toggle.status === 'pending'}
            onConfirm={() => void runToggle(false)}
          >
            Resources on it refuse new work.
          </InlineConfirm>
        ) : (
          <InlineConfirm
            label={
              <>
                Enable<span class="visually-hidden"> {c.display_name}</span>
              </>
            }
            confirm="Enable"
            busy={toggle.status === 'pending'}
            onConfirm={() => void runToggle(true)}
          >
            Resources on it accept new work again.
          </InlineConfirm>
        )}
      </div>
      <ActionStatus state={toggle} pending="Saving" />
      <ActionStatus state={test} pending="Testing connection" />
      <div role="status">
        {test.status === 'ok' && (
          <p class={`notice notice-${test.data.ok ? 'ok' : 'warn'}`}>
            {test.data.detail} ({test.data.latency_ms} ms)
          </p>
        )}
      </div>
      <Announce text={saved} />
      {editing && (
        <div id={`conn-form-${c.id}`} class="card-form">
          <h3 class="card-form-title">Edit connection</h3>
          <ConnectionForm
            existing={c}
            onDone={() => {
              resetTest();
              setEditing(false);
              setSaved('Saved. The next request uses the new settings.');
              onChange();
            }}
            onCancel={() => setEditing(false)}
          />
        </div>
      )}
    </Section>
  );
}
