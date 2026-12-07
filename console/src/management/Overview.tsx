/**
 * The operator's first view: what needs a decision now. Each line comes from an API read made when
 * the view opens, and each line links to the screen where the decision is made. A read that fails
 * says so with its own Try again, so a failure never reads as "nothing needs you".
 */
import type { JSX } from 'preact';
import { useState } from 'preact/hooks';
import { requestAll, type Page as ListPage } from '../lib/api.ts';
import { count, heldCost } from '../lib/format.ts';
import { useLoad, type Load } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import { credentialsOf, type AdminOverviewResponse, type App, type Resource, type UsageRow } from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { Announce, ErrorNotice, Loading, Show } from '../components/State.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActivateButton } from './ActivateButton.tsx';
import { allowanceWarning, gatewayOverviewRows, LIST_LIMIT, loadAdminOverview } from './overviewSummary.ts';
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
  const [spend, reloadSpend] = useLoad('ov-spend', loadUsage);
  const [overview, reloadOverview] = useLoad('ov-summary', loadAdminOverview);

  // Usage rows carry only the app ID; name them once the fleet is in.
  const appNames = new Map(fleet.status === 'ok' ? fleet.data.apps.map((a) => [a.id, a.display_name]) : []);
  const appName = (id: string) => appNames.get(id) || id;

  const refresh = () => {
    reloadFleet();
    reloadSpend();
    reloadOverview();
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
        spend={spend}
        overview={overview}
        retries={[reloadFleet, reloadSpend, reloadOverview]}
        appName={appName}
        onActivated={(rel) => {
          if (rel) setLive(`Release ${rel} is live.`);
          reloadFleet();
        }}
      />
      <GatewaySummary overview={overview} reload={reloadOverview} />
    </Page>
  );
}

function NeedsYou({
  fleet,
  spend,
  overview,
  retries,
  appName,
  onActivated,
}: {
  fleet: Load<Fleet>;
  spend: Load<ListPage<UsageRow>>;
  overview: Load<AdminOverviewResponse>;
  retries: [() => void, () => void, () => void];
  appName: (id: string) => string;
  onActivated: (release: string) => void;
}) {
  const items: JSX.Element[] = [];
  const unresolved = overview.status === 'ok' ? overview.data.unresolved : null;
  if (unresolved && unresolved.count > 0) {
    const n = unresolved.count;
    items.push(
      <li key="unresolved" class="attention-alert">
        <span>
          <strong>
            {count(n)} unresolved {n === 1 ? 'charge' : 'charges'}
          </strong>{' '}
          with {heldCost(unresolved.held_cost_micros, false)} of estimated cost and no known outcome.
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
  const activeLocks = overview.status === 'ok' ? overview.data.guardrails.active_locks : 0;
  if (activeLocks > 0) {
    const n = activeLocks;
    items.push(
      <li key="guardrail-locks" class="attention-alert">
        <span>
          <strong>
            {count(n)} active guardrail {n === 1 ? 'lockout' : 'lockouts'}
          </strong>{' '}
          blocking model calls after repeated policy hits.
        </span>
        <a class="button button-small button-primary" href={href('operations', 'guardrails')}>
          Review lockouts
        </a>
      </li>,
    );
  }
  const loads = [fleet, spend, overview];
  const [retryFleet, retrySpend, retryOverview] = retries;
  const failures = [
    [fleet, retryFleet],
    [spend, retrySpend],
    [overview, retryOverview],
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

function GatewaySummary({ overview, reload }: { overview: Load<AdminOverviewResponse>; reload: () => void }) {
  return (
    <Section title="Gateway and governance" panel={false}>
      <p class="small">
        Gateway endpoints include <code>/v1/chat/completions</code>, <code>/v1/responses</code>, <code>/v1/messages</code>,{' '}
        <code>/v1/embeddings</code>, and <code>/mcp</code>. Scrape Prometheus metrics at <code>/api/v1/admin/metrics</code>.
      </p>
      <Show load={overview} label="Loading gateway summary" retry={reload}>
        {(s) => (
          <DataTable
            label="Gateway and governance summary"
            rows={gatewayOverviewRows(s)}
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
