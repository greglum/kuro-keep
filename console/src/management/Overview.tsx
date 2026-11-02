/**
 * The operator's first view: is everything serving, what changed, and what needs a decision.
 * Every line comes from an API read made when the view opens; each block loads and fails on its
 * own, so one slow read never blanks the page.
 */
import type { JSX } from 'preact';
import { useState } from 'preact/hooks';
import { request, requestAll, type AllItems, type Page as ListPage } from '../lib/api.ts';
import { count, countOf, dollars, manyIssuers, personLabel } from '../lib/format.ts';
import { useLoad, type Load } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import {
  credentialsOf,
  type App,
  type AuditEvent,
  type PaidOperation,
  type Principal,
  type Resource,
  type UsageRow,
} from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { Time } from '../components/Controls.tsx';
import { Announce, Empty, Loading, Show } from '../components/State.tsx';
import { ActivateButton } from './ActivateButton.tsx';
import { loadReleases, readyRelease, type ReleaseList } from './releaseStatus.ts';
import { auditLabel, outcomeBadge } from './Records.tsx';
import { loadUsage, share, tokensUsed } from './Usage.tsx';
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
  const [audit, reloadAudit] = useLoad('ov-audit', async (signal) => {
    const [events, people] = await Promise.all([
      request<ListPage<AuditEvent>>('/admin/audit', { signal, query: { limit: 60 } }),
      requestAll<Principal>('/admin/principals', { signal }).then(
        (p) => p.data.items,
        () => [] as Principal[],
      ),
    ]);
    const many = manyIssuers(people);
    const names = new Map(people.map((p) => [p.id, personLabel(p, many)]));
    // Changes, not sign-ins: those are in the audit log.
    const changes = events.data.items.filter((e) => !e.action.startsWith('auth.')).slice(0, 8);
    return { data: { events: changes, names }, requestId: events.requestId };
  });

  // Usage rows carry only the app ID; name them as the Apps card does once the fleet is in.
  const appNames = new Map(fleet.status === 'ok' ? fleet.data.apps.map((a) => [a.id, a.display_name]) : []);
  const appName = (id: string) => appNames.get(id) || id;

  const refresh = () => {
    reloadFleet();
    reloadUnresolved();
    reloadSpend();
    reloadAudit();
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
        appName={appName}
        onActivated={(rel) => {
          if (rel) setLive(`Release ${rel} is live.`);
          reloadFleet();
          reloadAudit();
        }}
      />
      <div class="split">
        <Section title="Apps" aside={<a href={href('apps')}>All apps</a>}>
          <Show load={fleet} label="Loading apps" retry={reloadFleet}>
            {(f) => <AppHealth fleet={f} />}
          </Show>
        </Section>
        <Section title="Spending this period" aside={<a href={href('operations', 'usage')}>Allowances</a>}>
          <Show load={spend} label="Loading usage" retry={reloadSpend}>
            {(s) => <SpendList rows={s.items} appName={appName} />}
          </Show>
        </Section>
      </div>
      <Section title="Recent changes" aside={<a href={href('operations', 'audit')}>Audit log</a>}>
        <Show load={audit} label="Loading recent changes" retry={reloadAudit}>
          {({ events, names }) =>
            events.length === 0 ? (
              <Empty>
                <p>No changes recorded in the retention window.</p>
              </Empty>
            ) : (
              <ol class="feed">
                {events.map((e) => (
                  <li key={e.id}>
                    <span class="feed-what">
                      <strong>{auditLabel(e.action)}</strong> <code>{e.target_id}</code>
                    </span>
                    <span class="feed-meta">
                      {outcomeBadge(e.outcome, true)}
                      <span>{e.actor ? (names.get(e.actor) ?? 'Unknown person') : 'System'}</span>
                      <Time value={e.at} />
                    </span>
                  </li>
                ))}
              </ol>
            )
          }
        </Show>
      </Section>
    </Page>
  );
}

function NeedsYou({
  fleet,
  unresolved,
  spend,
  appName,
  onActivated,
}: {
  fleet: Load<Fleet>;
  unresolved: Load<AllItems<PaidOperation>>;
  spend: Load<ListPage<UsageRow>>;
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
          with {unresolved.data.truncated ? 'at least' : 'about'} {dollars(held)} of estimated cost and no known outcome.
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
  const loading = [fleet, unresolved, spend].some((l) => l.status === 'loading');
  const failed = [fleet, unresolved, spend].filter((l) => l.status === 'error').length;
  return (
    <Section title="Needs you">
      {items.length > 0 ? (
        <ul class="attention">{items}</ul>
      ) : loading ? (
        <Loading label="Checking" />
      ) : (
        <p class="all-clear">Nothing needs you. No unresolved charges, no releases waiting, every app enabled and serving.</p>
      )}
      {failed > 0 && <p class="small">Some checks could not load; their blocks below say why.</p>}
    </Section>
  );
}

function AppHealth({ fleet }: { fleet: Fleet }) {
  if (fleet.apps.length === 0)
    return (
      <Empty>
        <p>
          No apps yet. <a href={href('apps')}>Register one</a>, then upload its first release.
        </p>
      </Empty>
    );
  return (
    <ul class="rows">
      {fleet.apps.map((a) => {
        const list = fleet.releases[a.id];
        const active = list?.items.find((r) => r.release === a.active_release);
        return (
          <li key={a.id}>
            <a class="row-main" href={href('apps', a.id)}>
              <span class="row-title">{a.display_name}</span>
              <span class="row-sub">
                {a.active_release ? (
                  <>
                    <code>{a.active_release}</code> live
                    {/* `Time` reads relatively ("3 hours ago"), so "since" would not fit. */}
                    {active?.active_since ? (
                      <>
                        , activated <Time value={active.active_since} />
                      </>
                    ) : null}
                  </>
                ) : (
                  'No live release'
                )}
              </span>
            </a>
            <span class={`badge ${!a.enabled ? 'badge-bad' : a.active_release ? 'badge-ok' : 'badge-off'}`}>
              {!a.enabled ? 'Disabled' : a.active_release ? 'Serving' : 'Idle'}
            </span>
          </li>
        );
      })}
    </ul>
  );
}

function SpendList({ rows, appName }: { rows: UsageRow[]; appName: (id: string) => string }) {
  if (rows.length === 0)
    return (
      <Empty>
        <p>No apps to show.</p>
      </Empty>
    );
  return (
    <ul class="rows">
      {rows.map((row) => {
        const used = share(row);
        return (
          <li key={row.app_id} class="spend">
            <span class="row-main">
              <span class="row-title">{appName(row.app_id)}</span>
              <span class="row-sub">
                {dollars(row.settled_cost_micros)}
                {row.cost_limit_micros != null ? ` of ${dollars(row.cost_limit_micros)}` : ''} · {count(tokensUsed(row))}
                {row.token_limit != null ? ` of ${count(row.token_limit)}` : ''} tokens
                {row.token_limit == null && row.cost_limit_micros == null ? ' · no limit' : ''}
              </span>
            </span>
            {used != null && (
              <span class={`gauge${used >= NEAR ? ' gauge-near' : ''}`} aria-hidden="true">
                <span style={{ inlineSize: `${Math.max(2, Math.min(1, used) * 100)}%` }} />
              </span>
            )}
          </li>
        );
      })}
    </ul>
  );
}
