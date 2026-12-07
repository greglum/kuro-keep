/**
 * The operator's first view: what needs a decision now. Each line comes from an API read made when
 * the view opens, and each line links to the screen where the decision is made. A read that fails
 * says so with its own Try again, so a failure never reads as "nothing needs you".
 */
import type { JSX } from 'preact';
import { useState } from 'preact/hooks';
import { request, requestAll, type AllItems, type Page as ListPage } from '../lib/api.ts';
import { count, countOf, dollars, heldCost } from '../lib/format.ts';
import { useLoad, type Load } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import {
  credentialsOf,
  type ApiKey,
  type App,
  type GuardrailLock,
  type GuardrailPolicy,
  type ModelRoute,
  type PaidOperation,
  type PromptSummary,
  type Resource,
  type UsageBreakdown,
  type UsageRow,
} from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { Announce, ErrorNotice, Loading, Show } from '../components/State.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActivateButton } from './ActivateButton.tsx';
import { allowanceWarning, LIST_LIMIT, summarizeGateway, type GatewayOverviewSummary } from './overviewSummary.ts';
import { loadReleases, readyRelease, type ReleaseList } from './releaseStatus.ts';
import { loadUsage } from './Usage.tsx';
import { resourceHref } from './catalog.ts';

interface Fleet {
  apps: App[];
  releases: Record<string, ReleaseList | null>;
  resources: Resource[];
}

export function OverviewView() {
  const [live, setLive] = useState('');
  const [fleet, reloadFleet] = useLoad('ov-fleet', async (signal) => {
    const [a, r] = await Promise.all([
      requestAll<App>('/admin/apps', { signal }),
      requestAll<Resource>('/admin/resources', { signal }),
    ]);
    const lists = await Promise.all(
      a.data.items.map((app) =>
        loadReleases(app.id, signal).then(
          (x) => x.data,
          () => null,
        ),
      ),
    );
    const releases: Fleet['releases'] = {};
    a.data.items.forEach((app, i) => (releases[app.id] = lists[i] ?? null));
    return { data: { apps: a.data.items, releases, resources: r.data.items } as Fleet, requestId: a.requestId };
  });
  const [unresolved, reloadUnresolved] = useLoad('ov-unresolved', (signal) =>
    requestAll<PaidOperation>('/admin/operations', { signal, query: { state: 'unresolved' } }),
  );
  const [spend, reloadSpend] = useLoad('ov-spend', loadUsage);
  const [gateway, reloadGateway] = useLoad('ov-gateway', async (signal) => {
    const [keys, routes, prompts, policies, locks, breakdown] = await Promise.all([
      request<{ items: ApiKey[] }>('/admin/api-keys', { signal, query: { include_revoked: 'false', limit: LIST_LIMIT } }),
      request<{ items: ModelRoute[] }>('/admin/routes', { signal, query: { limit: LIST_LIMIT } }),
      request<{ items: PromptSummary[] }>('/admin/prompts', { signal, query: { limit: LIST_LIMIT } }),
      request<{ items: GuardrailPolicy[] }>('/admin/guardrails', { signal, query: { limit: LIST_LIMIT } }),
      request<{ items: GuardrailLock[] }>('/admin/guardrails/locks', { signal, query: { limit: LIST_LIMIT } }),
      request<UsageBreakdown>('/admin/usage/breakdown', { signal, query: { days: 30 } }),
    ]);
    return {
      data: summarizeGateway({
        keys: keys.data.items,
        routes: routes.data.items,
        prompts: prompts.data.items,
        policies: policies.data.items,
        locks: locks.data.items,
        breakdown: breakdown.data,
      }),
      requestId: breakdown.requestId,
    };
  });

  // Usage rows carry only the app ID; name them once the fleet is in.
  const appNames = new Map(fleet.status === 'ok' ? fleet.data.apps.map((a) => [a.id, a.display_name]) : []);
  const appName = (id: string) => appNames.get(id) || id;

  const refresh = () => {
    reloadFleet();
    reloadUnresolved();
    reloadSpend();
    reloadGateway();
  };

  return (
    <Page
      title="Overview"
      actions={
        <button type="button" class="button button-small" onClick={refresh}>
          Refresh
        </button>
      }
    >
      <Announce text={live} />
      <NeedsYou
        fleet={fleet}
        unresolved={unresolved}
        spend={spend}
        gateway={gateway}
        retries={[reloadFleet, reloadUnresolved, reloadSpend, reloadGateway]}
        appName={appName}
        onActivated={(rel) => {
          if (rel) setLive(`Release ${rel} is live.`);
          reloadFleet();
        }}
      />
      <GatewaySummary gateway={gateway} reload={reloadGateway} />
    </Page>
  );
}

function NeedsYou({
  fleet,
  unresolved,
  spend,
  gateway,
  retries,
  appName,
  onActivated,
}: {
  fleet: Load<Fleet>;
  unresolved: Load<AllItems<PaidOperation>>;
  spend: Load<ListPage<UsageRow>>;
  gateway: Load<GatewayOverviewSummary>;
  /** Reloads for fleet, unresolved, spend, and gateway, in that order. */
  retries: [() => void, () => void, () => void, () => void];
  appName: (id: string) => string;
  onActivated: (release: string) => void;
}) {
  const items: JSX.Element[] = [];
  if (unresolved.status === 'ok' && unresolved.data.items.length > 0) {
    const n = unresolved.data.items.length;
    // Summed over the loaded pages only, so a truncated list makes it a lower bound.
    const held = unresolved.data.items.reduce((sum, op) => sum + (op.est_cost_micros ?? 0), 0);
    items.push(
      <li key="unresolved" class="attention-alert">
        <span>
          <strong>
            {countOf(n, unresolved.data.truncated)} unresolved {n === 1 ? 'charge' : 'charges'}
          </strong>{' '}
          with {heldCost(held, unresolved.data.truncated)} of estimated cost and no known outcome.
        </span>
        <a class="button button-small button-primary" href={href('operations', 'unresolved')}>
          Reconcile
        </a>
      </li>,
    );
  }
  if (fleet.status === 'ok') {
    const { apps, releases, resources } = fleet.data;
    for (const app of apps) {
      const list = releases[app.id];
      const ready = list ? readyRelease(list) : null;
      if (list && ready)
        items.push(
          <li key={`ready-${app.id}`}>
            <span>
              <a href={href('apps', app.id)}>{app.display_name}</a> has <code>{ready.release}</code> ready to go live.
            </span>
            <ActivateButton appId={app.id} list={list} release={ready} onDone={onActivated} />
          </li>,
        );
      if (!app.enabled)
        items.push(
          <li key={`off-${app.id}`}>
            <span>
              <a href={href('apps', app.id)}>{app.display_name}</a> is disabled. Its origin refuses requests.
            </span>
          </li>,
        );
      else if (!app.active_release && !ready)
        items.push(
          <li key={`none-${app.id}`}>
            <span>
              <a href={href('apps', app.id)}>{app.display_name}</a> has no live release.
            </span>
            <a class="button button-small" href={href('apps', app.id)}>
              Upload
            </a>
          </li>,
        );
    }
    for (const r of resources) {
      const missing = credentialsOf(r).filter(([, c]) => !c.set);
      if (r.enabled && missing.length > 0)
        items.push(
          <li key={`cred-${r.id}`} class="attention-alert">
            <span>
              <a href={resourceHref(r)}>{r.display_name}</a> can’t reach its {missing.map(([n]) => n).join(', ')}: the reference
              does not resolve on the server.
            </span>
          </li>,
        );
    }
  }
  if (spend.status === 'ok') {
    for (const row of spend.data.items) {
      const warning = allowanceWarning(row);
      if (warning)
        items.push(
          <li key={`spend-${row.app_id}`}>
            <span>
              <strong>{appName(row.app_id)}</strong> has used {warning.percent}% of its allowance this month
              {warning.held && `, including ${warning.held}`}.
            </span>
            <a class="button button-small" href={href('operations', 'usage')}>
              Allowance
            </a>
          </li>,
        );
    }
  }
  if (gateway.status === 'ok' && gateway.data.activeLocks > 0) {
    const n = gateway.data.activeLocks;
    items.push(
      <li key="guardrail-locks" class="attention-alert">
        <span>
          <strong>
            {count(n)}{gateway.data.locksCapped && '+'} active guardrail{' '}
            {n === 1 && !gateway.data.locksCapped ? 'lockout' : 'lockouts'}
          </strong>{' '}
          blocking model calls after repeated policy hits.
        </span>
        <a class="button button-small button-primary" href={href('operations', 'guardrails')}>
          Review lockouts
        </a>
      </li>,
    );
  }
  const loads = [fleet, unresolved, spend, gateway];
  const [retryFleet, retryUnresolved, retrySpend, retryGateway] = retries;
  const failures = [
    [fleet, retryFleet],
    [unresolved, retryUnresolved],
    [spend, retrySpend],
    [gateway, retryGateway],
  ] as const;
  const loading = loads.some((l) => l.status === 'loading');
  const failed = loads.some((l) => l.status === 'error');
  return (
    <Section title="Needs you">
      {items.length > 0 ? (
        <ul class="attention">{items}</ul>
      ) : loading ? (
        <Loading label="Checking" />
      ) : failed ? null : (
        <p class="all-clear">Nothing needs you. No unresolved charges, no releases waiting, every app enabled and serving.</p>
      )}
      {spend.status === 'ok' && spend.data.items.length >= LIST_LIMIT && (
        <p class="small dim">Allowance warnings checked the first {LIST_LIMIT} apps (the usage endpoint limit).</p>
      )}
      {failures.map(([l, retry], i) => (l.status === 'error' ? <ErrorNotice key={i} error={l.error} retry={retry} /> : null))}
    </Section>
  );
}

function GatewaySummary({ gateway, reload }: { gateway: Load<GatewayOverviewSummary>; reload: () => void }) {
  return (
    <Section title="Gateway and governance" panel={false}>
      <p class="small">
        Gateway endpoints: <code>/v1/*</code> (OpenAI-compatible) and <code>/mcp</code> (Streamable HTTP). Prometheus scrape
        endpoint: <code>/api/v1/admin/metrics</code>.
      </p>
      <Show load={gateway} label="Loading gateway summary" retry={reload}>
        {(s) => (
          <DataTable
            label="Gateway and governance summary"
            rows={[
              {
                id: 'keys',
                area: 'Virtual API keys',
                detail: `${count(s.activeKeys)} active (${s.keysCapped ? `first ${LIST_LIMIT} shown` : `${count(s.totalKeys)} shown`})`,
                to: href('access', 'keys'),
                linkLabel: 'Manage keys',
              },
              {
                id: 'routing',
                area: 'Model routing aliases',
                detail: `${count(s.enabledRoutes)} enabled (${s.routesCapped ? `first ${LIST_LIMIT} shown` : `${count(s.totalRoutes)} shown`})`,
                to: href('resources', 'routing'),
                linkLabel: 'Configure routes',
              },
              {
                id: 'prompts',
                area: 'Prompt registry',
                detail: `${count(s.enabledPrompts)} enabled (${s.promptsCapped ? `first ${LIST_LIMIT} shown` : `${count(s.totalPrompts)} shown`})`,
                to: href('resources', 'prompts'),
                linkLabel: 'Manage prompts',
              },
              {
                id: 'guardrails',
                area: 'Guardrails and lockouts',
                detail: `${count(s.enabledGuardrails)}${s.guardrailsCapped ? '+' : ''} enabled · ${count(s.activeLocks)}${s.locksCapped ? '+' : ''} active ${s.activeLocks === 1 && !s.locksCapped ? 'lockout' : 'lockouts'}`,
                to: href('operations', 'guardrails'),
                linkLabel: 'Inspect guardrails',
              },
              {
                id: 'usage',
                area: '30-day governed traffic',
                detail: `${count(s.requests30d)} ${s.requests30d === 1 ? 'request' : 'requests'} · ${dollars(s.costMicros30d)} charged · ${count(s.guardrailEvents30d)} guardrail ${s.guardrailEvents30d === 1 ? 'hit' : 'hits'}${s.guardrailHitsTruncated ? ' (top 100 groups)' : ''}`,
                to: href('operations', 'usage'),
                linkLabel: 'Usage breakdown',
              },
            ]}
            rowKey={(r) => r.id}
            columns={[
              { label: 'Area', head: true, cell: (r) => r.area },
              { label: 'State', cell: (r) => r.detail },
              {
                label: 'Open',
                actions: true,
                hiddenLabel: true,
                cell: (r) => (
                  <a class="button button-small" href={r.to}>
                    {r.linkLabel}
                  </a>
                ),
              },
            ]}
          />
        )}
      </Show>
    </Section>
  );
}
