/**
 * Resources grouped by what an app can do with them: language, embedding and decision models, SQL
 * databases and search. A model is listed in every model group whose capability it serves. Each
 * group filters by provider; connections have their own page under the same nav.
 */
import { useState } from 'preact/hooks';
import { requestAll } from '../lib/api.ts';
import { useLoad } from '../lib/hooks.ts';
import type { Connection, Resource } from '../lib/types.ts';
import { Page, Section, SubNav } from '../components/Page.tsx';
import { Announce, Empty, Show } from '../components/State.tsx';
import { ConnectionsView } from './ConnectionsView.tsx';
import { ResourceCard } from './ResourceCard.tsx';
import { ResourceForm } from './ResourceForm.tsx';
import { SqlResourceForm } from './SqlResourceForm.tsx';
import { ConnectionsFailed, ModelResourceForm } from './ModelResourceForm.tsx';
import { GROUPS, groupFor, providerOf, type Group } from './catalog.ts';

export function ResourcesView({ route }: { route: string[] }) {
  if (route[0] === 'connections') return <ConnectionsView id={route[1]} nav={<ResourceNav current="connections" />} />;
  const group = groupFor(route[0]);
  return (
    <Page title={group.label} intro={<p>{group.intro}</p>}>
      <ResourceNav current={group.id} />
      <GroupList key={group.id} group={group} />
    </Page>
  );
}

function ResourceNav({ current }: { current: string }) {
  return (
    <SubNav
      label="Resource groups"
      base="resources"
      current={current}
      items={[...GROUPS.map((g) => ({ id: g.id, label: g.label })), { id: 'connections', label: 'Connections' }]}
    />
  );
}

interface Catalog {
  resources: Resource[];
  connections: Connection[];
  /** The connection list failed: rows still render, and say so instead of "Unknown connection". */
  connectionsFailed: boolean;
}

/** Connections name the provider of model resources; without them the rows still render. */
async function loadCatalog(signal: AbortSignal) {
  const [r, c] = await Promise.all([
    requestAll<Resource>('/admin/resources', { signal }),
    requestAll<Connection>('/admin/connections', { signal }).then(
      (x) => x.data.items,
      () => null,
    ),
  ]);
  const data: Catalog = { resources: r.data.items, connections: c ?? [], connectionsFailed: c === null };
  return { data, requestId: r.requestId };
}

const ALL = '';

function GroupList({ group }: { group: Group }) {
  const [catalog, reload] = useLoad(`catalog-${group.id}`, loadCatalog);
  const [provider, setProvider] = useState(ALL);
  // Each add remounts the form empty, so a second submit cannot resend the same ID.
  const [added, setAdded] = useState(0);
  const onAdded = () => {
    setAdded((n) => n + 1);
    reload();
  };
  const filterId = `filter-${group.id}`;
  return (
    <>
      <Section title="Registered" panel={false}>
        <Show load={catalog} label="Loading resources" retry={reload}>
          {({ resources, connections, connectionsFailed }) => {
            const byId = new Map(connections.map((c) => [c.id, c]));
            const inGroup = resources.filter((r) => r.capabilities.includes(group.capability));
            const providerOfRow = (r: Resource) => providerOf(r, byId, connectionsFailed);
            const providers = [...new Set(inGroup.map(providerOfRow))].toSorted();
            const shown = provider === ALL ? inGroup : inGroup.filter((r) => providerOfRow(r) === provider);
            const failedNotice = connectionsFailed && group.kind === 'model' && <ConnectionsFailed retry={reload} />;
            if (inGroup.length === 0)
              return (
                <>
                  {failedNotice}
                  <Empty>
                    <p>No {group.label.toLowerCase()} yet. Add one below.</p>
                  </Empty>
                </>
              );
            return (
              <>
                {failedNotice}
                <div class="toolbar">
                  <label class="field field-narrow" for={filterId}>
                    <span>{group.kind === 'sql' ? 'Engine' : 'Provider'}</span>
                    <select id={filterId} value={provider} onChange={(e) => setProvider(e.currentTarget.value)}>
                      <option value={ALL}>{group.kind === 'sql' ? 'All engines' : 'All providers'}</option>
                      {providers.map((p) => (
                        <option key={p} value={p}>
                          {p}
                        </option>
                      ))}
                    </select>
                  </label>
                  <p class="result-count" aria-live="polite">
                    {shown.length === inGroup.length ? `${inGroup.length} shown` : `${shown.length} of ${inGroup.length} shown`}
                  </p>
                </div>
                {shown.length === 0 ? (
                  <Empty>
                    <p>None from {provider}.</p>
                  </Empty>
                ) : (
                  <ul class="cards">
                    {shown.map((r) => (
                      <li key={r.id}>
                        <ResourceCard
                          resource={r}
                          connections={connections}
                          connectionsFailed={connectionsFailed}
                          group={group}
                          onChange={reload}
                        />
                      </li>
                    ))}
                  </ul>
                )}
              </>
            );
          }}
        </Show>
      </Section>
      <details class="disclosure">
        <summary>Add a {group.noun}</summary>
        <Announce key={added} text={added ? `Added the ${group.noun}. It is listed under Registered.` : ''} />
        {group.kind === 'model' ? (
          <ModelResourceForm
            key={added}
            capability={group.capability}
            connections={catalog.status === 'ok' ? catalog.data.connections : []}
            {...(catalog.status === 'ok' && catalog.data.connectionsFailed ? { retryConnections: reload } : {})}
            onDone={onAdded}
          />
        ) : group.kind === 'sql' ? (
          <SqlResourceForm key={added} onDone={onAdded} />
        ) : (
          <ResourceForm
            key={added}
            kind={group.kind}
            connections={catalog.status === 'ok' ? catalog.data.connections : []}
            onDone={onAdded}
          />
        )}
      </details>
    </>
  );
}
