/**
 * Resources -> Routing: model routing aliases supporting ordered failover and weighted distribution.
 */
import type { JSX } from 'preact';
import { useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction, useLoad, useLoadAll } from '../lib/hooks.ts';
import type { App, ModelRoute, Resource, RouteStrategy } from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { InlineConfirm, SubmitButton, StatusBadge } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show, useFieldFeedback } from '../components/State.tsx';
import { buildRouteBody, formatEwmaMs, healthBadge, healthLabel, type TargetDraft } from './routeBody.ts';

interface TargetRow extends TargetDraft {
  key: number;
}

export function RoutingView({ nav }: { nav: JSX.Element }) {
  const [id, setId] = useState('');
  const [displayName, setDisplayName] = useState('');
  const [appId, setAppId] = useState('');
  const [strategy, setStrategy] = useState<RouteStrategy>('failover');
  const nextTargetKeyRef = useRef(1);
  const newTargetRow = (): TargetRow => ({ key: nextTargetKeyRef.current++, resource_id: '', weight: '100' });
  const [targets, setTargets] = useState<TargetRow[]>(() => [{ key: 0, resource_id: '', weight: '100' }]);
  const [enabled, setEnabled] = useState(true);

  const [routesLoad, reload] = useLoad('model-routes', (signal) =>
    request<{ items: ModelRoute[] }>('/admin/routes', { signal, query: { limit: 200 } }),
  );
  const [modelsLoad] = useLoadAll<Resource>('route-models', '/admin/resources');
  const [appsLoad] = useLoadAll<App>('route-apps', '/admin/apps');

  const modelChoices = modelsLoad.status === 'ok' ? modelsLoad.data.items.filter((r) => r.kind === 'model' && r.enabled) : [];
  const apps = appsLoad.status === 'ok' ? appsLoad.data.items : [];

  const built = buildRouteBody({
    id,
    display_name: displayName,
    app_id: appId,
    strategy,
    targets,
    enabled,
  });

  const [createState, createRoute, resetCreate] = useAction(
    (body: Record<string, unknown>) =>
      request<ModelRoute>('/admin/routes', { method: 'POST', body }).then((r) => {
        setId('');
        setDisplayName('');
        setAppId('');
        setStrategy('failover');
        setTargets([newTargetRow()]);
        setEnabled(true);
        return r;
      }),
    reload,
  );

  const [toggleState, toggleRoute] = useAction(
    (route: ModelRoute) =>
      request<ModelRoute>(`/admin/routes/${encodeURIComponent(route.id)}`, {
        method: 'PATCH',
        body: { enabled: !route.enabled },
      }),
    reload,
  );

  const [deleteState, deleteRoute] = useAction(
    (routeId: string) => request<{ deleted: boolean }>(`/admin/routes/${encodeURIComponent(routeId)}`, { method: 'DELETE' }),
    reload,
  );

  function clearCreateError() {
    if (createState.status !== 'pending') resetCreate();
  }

  function updateTarget(idx: number, patch: Partial<TargetDraft>) {
    clearCreateError();
    setTargets((prev) => prev.map((t, i) => (i === idx ? { ...t, ...patch } : t)));
  }

  function removeTarget(idx: number) {
    clearCreateError();
    setTargets((prev) => prev.filter((_, i) => i !== idx));
  }

  function addTarget() {
    clearCreateError();
    setTargets((prev) => [...prev, newTargetRow()]);
  }

  const fields = useFieldFeedback(createState);
  return (
    <Page
      title="Model routing"
      intro={
        <p>
          Configure virtual model aliases for OpenAI-compatible clients. Failover aliases retry backups on upstream outage or
          saturation; weighted aliases balance load; lowest latency prefers the fastest healthy target.
        </p>
      }
    >
      {nav}
      <Section title="Configured routes" panel={false}>
        <ActionStatus state={toggleState} pending="Updating route" />
        <ActionStatus state={deleteState} pending="Deleting route" />
        <Show load={routesLoad} label="Loading model routes" retry={reload}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No model routes configured yet.</p>
              </Empty>
            ) : (
              <>
                {page.items.length >= 200 && <p class="small dim">Showing the first 200 model routes (the endpoint limit).</p>}
                <DataTable
                  label="Model routes table"
                  rows={page.items}
                  rowKey={(r) => r.id}
                  columns={[
                    {
                      label: 'Alias',
                      head: true,
                      cell: (r) => (
                        <>
                          <code>{r.id}</code> <span class="dim">({r.display_name})</span>
                        </>
                      ),
                    },
                    { label: 'App scope', cell: (r) => r.app_id ?? <span class="dim">All apps</span> },
                    { label: 'Strategy', cell: (r) => r.strategy },
                    {
                      label: 'Targets',
                      wrap: true,
                      cell: (r) => (
                        <>
                          {r.targets.map((t, i) => {
                            const ewma = formatEwmaMs(t.target_health?.ewma_ms);
                            return (
                              <span key={t.resource_id}>
                                {i > 0 ? ' → ' : null}
                                <code>{r.strategy === 'weighted' ? `${t.resource_id} (${t.weight})` : t.resource_id}</code>
                                {t.target_health ? (
                                  <>
                                    {' '}
                                    <span class={healthBadge(t.target_health.state)}>{healthLabel(t.target_health.state)}</span>
                                    {ewma ? (
                                      <>
                                        {' '}
                                        <span class="badge">{ewma}</span>
                                      </>
                                    ) : null}
                                  </>
                                ) : null}
                              </span>
                            );
                          })}
                        </>
                      ),
                    },
                    {
                      label: 'Status',
                      cell: (r) => <StatusBadge enabled={r.enabled} />,
                    },
                    {
                      label: 'Actions',
                      actions: true,
                      hiddenLabel: true,
                      cell: (r) => (
                        <span class="actions">
                          <button
                            type="button"
                            class="button button-small"
                            aria-disabled={toggleState.status === 'pending' || undefined}
                            onClick={() => {
                              if (toggleState.status !== 'pending') void toggleRoute(r);
                            }}
                          >
                            {r.enabled ? 'Disable' : 'Enable'}
                            <span class="visually-hidden"> {r.id}</span>
                          </button>{' '}
                          <InlineConfirm
                            label={
                              <>
                                Delete<span class="visually-hidden"> {r.id}</span>
                              </>
                            }
                            confirm="Delete route"
                            busy={deleteState.status === 'pending'}
                            onConfirm={() => void deleteRoute(r.id)}
                          >
                            Clients targeting model <code>{r.id}</code> will stop resolving to this alias.
                          </InlineConfirm>
                        </span>
                      ),
                    },
                  ]}
                />
              </>
            )
          }
        </Show>
      </Section>

      <details class="disclosure">
        <summary>Create model route</summary>
        <form
          class="form"
          onSubmit={(e) => {
            e.preventDefault();
            if (built.ok) void createRoute(built.body);
          }}
          onChange={clearCreateError}
        >
          <div class="form-grid">
            <label class="field">
              <span>Route alias ID</span>
              <input
                {...fields.props('id')}
                type="text"
                maxLength={40}
                placeholder="chat-prod"
                value={id}
                onInput={(e) => setId(e.currentTarget.value)}
                required
              />
              {fields.error('id')}
            </label>
            <label class="field">
              <span>Display name</span>
              <input
                {...fields.props('display_name')}
                type="text"
                maxLength={80}
                placeholder="Production Chat Failover"
                value={displayName}
                onInput={(e) => setDisplayName(e.currentTarget.value)}
                required
              />
              {fields.error('display_name')}
            </label>
            <label class="field">
              <span>App scope (optional)</span>
              <select {...fields.props('app_id')} value={appId} onChange={(e) => setAppId(e.currentTarget.value)}>
                <option value="">All apps (global)</option>
                {apps.map((a) => (
                  <option key={a.id} value={a.id}>
                    {a.display_name} ({a.id})
                  </option>
                ))}
              </select>
              {fields.error('app_id')}
            </label>
            <label class="field">
              <span>Strategy</span>
              <select value={strategy} onChange={(e) => setStrategy(e.currentTarget.value as RouteStrategy)}>
                <option value="failover">failover (ordered retry)</option>
                <option value="weighted">weighted (random primary + fallback)</option>
                <option value="lowest_latency">Lowest latency</option>
              </select>
            </label>
          </div>

          <fieldset {...fields.props('targets')} class="field">
            <legend>Ordered target models</legend>
            {targets.map((target, idx) => (
              <div class="form-grid" key={target.key}>
                <label class="field">
                  <span>Target #{idx + 1}</span>
                  <select
                    {...fields.props(`/targets/${idx}/resource_id`)}
                    value={target.resource_id}
                    onChange={(e) => updateTarget(idx, { resource_id: e.currentTarget.value })}
                    required
                  >
                    <option value="">Choose a model resource</option>
                    {modelChoices.map((m) => (
                      <option key={m.id} value={m.id}>
                        {m.display_name} ({m.id})
                      </option>
                    ))}
                  </select>
                  {fields.error(`/targets/${idx}/resource_id`)}
                </label>
                <label class="field">
                  <span>
                    Weight<span class="visually-hidden"> for target #{idx + 1}</span>
                  </span>
                  <input
                    {...fields.props(`/targets/${idx}/weight`)}
                    type="number"
                    min={1}
                    max={1000}
                    value={target.weight}
                    onInput={(e) => updateTarget(idx, { weight: e.currentTarget.value })}
                  />
                  {fields.error(`/targets/${idx}/weight`)}
                </label>
                {targets.length > 1 && (
                  <div class="field">
                    <button
                      type="button"
                      class="button button-small button-quiet"
                      onClick={() => removeTarget(idx)}
                    >
                      Remove target<span class="visually-hidden"> #{idx + 1}</span>
                    </button>
                  </div>
                )}
              </div>
            ))}
            {targets.length < 10 && (
              <p>
                <button
                  type="button"
                  class="button button-small"
                  onClick={addTarget}
                >
                  Add target model
                </button>
              </p>
            )}
            {fields.error('targets')}
          </fieldset>

          <label class="check">
            <input type="checkbox" checked={enabled} onChange={(e) => setEnabled(e.currentTarget.checked)} />
            <span>Enable route immediately</span>
          </label>
          {!built.ok && id.trim() !== '' && <p class="small">{built.error}</p>}
          <div class="form-actions">
            <SubmitButton busy={createState.status === 'pending'} disabled={!built.ok}>
              Create route
            </SubmitButton>
          </div>
          <ActionStatus state={createState} inline={[
              'id', 'display_name', 'app_id', 'targets',
              ...targets.flatMap((_, i) => [`/targets/${i}/resource_id`, `/targets/${i}/weight`]),
            ]} pending="Creating route" success={() => <p>Created model route.</p>} />
        </form>
      </details>
    </Page>
  );
}
