/**
 * Resources grouped by what an app can do with them: language, embedding and decision models, SQL
 * databases and search. A model is listed in every model group whose capability it serves; each
 * card names its provider. Connections and upstream MCP records have their own pages under the same nav.
 */
import { useState } from 'preact/hooks';
import { requestAll } from '../lib/api.ts';
import { useLoad } from '../lib/hooks.ts';
import type { Connection, Resource } from '../lib/types.ts';
import { Page, Section, SubNav } from '../components/Page.tsx';
import { Announce, Empty, Show } from '../components/State.tsx';
import { ConnectionsView } from './ConnectionsView.tsx';
import { McpUpstreamsView } from './McpUpstreamsView.tsx';
import { PromptsView } from './PromptsView.tsx';
import { RoutingView } from './RoutingView.tsx';
import { ResourceCard } from './ResourceCard.tsx';
import { ResourceForm } from './ResourceForm.tsx';
import { SqlResourceForm } from './SqlResourceForm.tsx';
import { ConnectionsFailed, ModelResourceForm } from './ModelResourceForm.tsx';
import { GROUPS, groupFor, type Group } from './catalog.ts';

export function ResourcesView({ route }: { route: string[] }) {
  if (route[0] === 'connections') return <ConnectionsView id={route[1]} nav={<ResourceNav current="connections" />} />;
  if (route[0] === 'prompts') return <PromptsView nav={<ResourceNav current="prompts" />} />;
  if (route[0] === 'routing') return <RoutingView nav={<ResourceNav current="routing" />} />;
  if (route[0] === 'mcp-upstreams') return <McpUpstreamsView nav={<ResourceNav current="mcp-upstreams" />} />;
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
      items={[
        ...GROUPS.map((g) => ({ id: g.id, label: g.label })),
        { id: 'routing', label: 'Routing' },
        { id: 'prompts', label: 'Prompts' },
        { id: 'connections', label: 'Connections' },
        { id: 'mcp-upstreams', label: 'MCP upstreams' },
      ]}
    />
  );
}

interface Catalog {
  resources: Resource[];
  connections: Connection[];
  /** The connection list failed: rows still render, and say so instead of "Unknown connection". */
  connectionsFailed: boolean;
  /** The resource list stopped at the read cap: a group with no rows may still have matches past it. */
  truncated: boolean;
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
  const data: Catalog = {
    resources: r.data.items,
    connections: c ?? [],
    connectionsFailed: c === null,
    truncated: r.data.truncated,
  };
  return { data, requestId: r.requestId };
}

function GroupList({ group }: { group: Group }) {
  const [catalog, reload] = useLoad(`catalog-${group.id}`, loadCatalog);
  // Each add remounts the form empty, so a second submit cannot resend the same ID.
  const [added, setAdded] = useState(0);
  const onAdded = () => {
    setAdded((n) => n + 1);
    reload();
  };
  return (
    <>
      <Section title="Registered" panel={false}>
        <Show load={catalog} label="Loading resources" retry={reload}>
          {({ resources, connections, connectionsFailed, truncated }) => {
            const inGroup = resources.filter((r) => r.capabilities.includes(group.capability));
            const failedNotice = connectionsFailed && group.kind === 'model' && <ConnectionsFailed retry={reload} />;
            if (inGroup.length === 0)
              return (
                <>
                  {failedNotice}
                  <Empty>
                    {truncated ? (
                      <p>No {group.noun}s in the loaded portion (the first 10,000 resources). More may lie past it.</p>
                    ) : (
                      <p>No {group.noun}s yet. Add one below.</p>
                    )}
                  </Empty>
                </>
              );
            return (
              <>
                {failedNotice}
                {truncated && (
                  <p class="notice notice-warn">Only the loaded portion is shown: the console reads at most 10,000 resources.</p>
                )}
                <ul class="cards">
                  {inGroup.map((r) => (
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
