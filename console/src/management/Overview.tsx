/**
 * The operator's first view: what needs a decision now. Each line comes from an API read made when
 * the view opens, and each line links to the screen where the decision is made. A read that fails
 * says so with its own Try again, so a failure never reads as "nothing needs you".
 */
import type { JSX } from 'preact';
import { useState } from 'preact/hooks';
import { requestAll, type AllItems, type Page as ListPage } from '../lib/api.ts';
import { countOf, heldCost } from '../lib/format.ts';
import { useLoad, type Load } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import { credentialsOf, type App, type PaidOperation, type Resource, type UsageRow } from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { Announce, ErrorNotice, Loading } from '../components/State.tsx';
import { ActivateButton } from './ActivateButton.tsx';
import { loadReleases, readyRelease, type ReleaseList } from './releaseStatus.ts';
import { loadUsage, share } from './Usage.tsx';
import { resourceHref } from './catalog.ts';

interface Fleet {
  apps: App[];
  releases: Record<string, ReleaseList | null>;
  resources: Resource[];
}

const NEAR = 0.8;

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

  // Usage rows carry only the app ID; name them once the fleet is in.
  const appNames = new Map(fleet.status === 'ok' ? fleet.data.apps.map((a) => [a.id, a.display_name]) : []);
  const appName = (id: string) => appNames.get(id) || id;

  const refresh = () => {
    reloadFleet();
    reloadUnresolved();
    reloadSpend();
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
        retries={[reloadFleet, reloadUnresolved, reloadSpend]}
        appName={appName}
        onActivated={(rel) => {
          if (rel) setLive(`Release ${rel} is live.`);
          reloadFleet();
        }}
      />
    </Page>
  );
}

function NeedsYou({
  fleet,
  unresolved,
  spend,
  retries,
  appName,
  onActivated,
}: {
  fleet: Load<Fleet>;
  unresolved: Load<AllItems<PaidOperation>>;
  spend: Load<ListPage<UsageRow>>;
  /** Reloads for fleet, unresolved and spend, in that order. */
  retries: [() => void, () => void, () => void];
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
      const used = share(row);
      if (used != null && used >= NEAR)
        items.push(
          <li key={`spend-${row.app_id}`}>
            <span>
              <strong>{appName(row.app_id)}</strong> has used {Math.min(999, Math.round(used * 100))}% of its allowance this
              month.
            </span>
            <a class="button button-small" href={href('operations', 'usage')}>
              Allowance
            </a>
          </li>,
        );
    }
  }
  const loads = [fleet, unresolved, spend];
  const [retryFleet, retryUnresolved, retrySpend] = retries;
  const failures = [
    [fleet, retryFleet],
    [unresolved, retryUnresolved],
    [spend, retrySpend],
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
      {failures.map(([l, retry], i) => (l.status === 'error' ? <ErrorNotice key={i} error={l.error} retry={retry} /> : null))}
    </Section>
  );
}
