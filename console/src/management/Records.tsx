/**
 * Paged metadata tables: requests and audit events. Only metadata is shown; the server never
 * stores prompts, rows, documents or model text in these records.
 */
import { useState } from 'preact/hooks';
import { nextCursor, request, requestAll, type Page as ListPage } from '../lib/api.ts';
import { billing, count, manyIssuers, personLabel, short } from '../lib/format.ts';
import { useLoad } from '../lib/hooks.ts';
import type { AuditEvent, Principal, RequestRecord } from '../lib/types.ts';
import { Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { Empty, Show } from '../components/State.tsx';

/** `release.activate` reads as "Release activate"; known actions get plain words. */
const ACTIONS: Record<string, string> = {
  'release.activate': 'Release activated',
  'release.retire': 'Release retired',
  'release.upload': 'Release uploaded',
  'grant.create': 'Grant added',
  'grant.delete': 'Grant removed',
  'corpus_grant.create': 'Corpus grant added',
  'corpus_grant.delete': 'Corpus grant removed',
  'operation.reconcile': 'Charge reconciled',
  'budget.update': 'Allowance changed',
  'app.create': 'App registered',
  'app.update': 'App changed',
  'resource.create': 'Resource added',
  'resource.revise': 'Resource revised',
  'resource.update': 'Resource changed',
  'principal.update': 'Operator role changed',
  'preview.create': 'Preview link made',
  'preview.open': 'Preview opened',
  'auth.login': 'Signed in',
  'auth.logout': 'Signed out',
  'principal.bootstrap_operator': 'First operator added',
  'control.dump': 'Backup taken',
};

export function auditLabel(action: string): string {
  const known = ACTIONS[action];
  if (known) return known;
  const words = action.replace(/[._]/g, ' ');
  return words.charAt(0).toUpperCase() + words.slice(1);
}

export function outcomeBadge(outcome: AuditEvent['outcome'], quietSuccess = false) {
  if (outcome === 'success') return quietSuccess ? null : <span class="badge badge-ok">Succeeded</span>;
  return <span class="badge badge-off">Refused</span>;
}

function usePaged<T>(path: string, query: Record<string, string | number | undefined>, limit: number) {
  const [cursors, setCursors] = useState<string[]>([]);
  const cursor = cursors[cursors.length - 1];
  const key = `${path}?${JSON.stringify(query)}&c=${cursor ?? ''}`;
  const [load, reload] = useLoad(key, (signal) => request<ListPage<T>>(path, { signal, query: { ...query, limit, cursor } }));
  const pager = (next: string | null | undefined) => (
    <div class="form-actions pager">
      {cursors.length > 0 && (
        <button type="button" class="button button-small" onClick={() => setCursors((c) => c.slice(0, -1))}>
          Newer
        </button>
      )}
      {next && (
        <button type="button" class="button button-small" onClick={() => setCursors((c) => [...c, next])}>
          Older
        </button>
      )}
      <button type="button" class="button button-small button-quiet" onClick={reload}>
        Refresh
      </button>
    </div>
  );
  return { load, reload, pager };
}

const REFUSED = new Set([
  'forbidden',
  'unauthenticated',
  'validation_failed',
  'not_found',
  'allowance_exhausted',
  'conflict',
  'csrf_failed',
  'unsupported_option',
  'unsupported_capability',
  'key_expired',
  'idempotency_conflict',
]);
// The client left or stopped reading: recorded, but not a middleware failure.
const CLIENT_SIDE = new Set(['client_disconnect', 'slow_client']);
const neutral = (o: string) => o === 'started' || REFUSED.has(o) || CLIENT_SIDE.has(o);
const outcomeOf = (o: string) => (
  <span class={`badge ${o === 'ok' ? 'badge-ok' : neutral(o) ? 'badge-off' : 'badge-bad'}`}>
    {o === 'ok' ? 'OK' : o.replace(/_/g, ' ')}
  </span>
);

export function RequestsTable({ app, limit = 50, label }: { app?: string; limit?: number; label: string }) {
  const { load, reload, pager } = usePaged<RequestRecord>('/admin/requests', { app }, limit);
  return (
    <Show load={load} label="Loading requests" retry={reload}>
      {(page) => (
        <>
          {page.items.length === 0 ? (
            <Empty>
              <p>No requests recorded{app ? ` for ${app}` : ''} in the retention window.</p>
            </Empty>
          ) : (
            <DataTable
              label={`${label} table`}
              rows={page.items}
              rowKey={(r) => r.id}
              columns={[
                {
                  label: 'Operation',
                  head: true,
                  cell: (r) =>
                    r.operation ? (
                      <>
                        <code>{r.operation}</code>
                        {r.resource_id && <span class="dim"> on {r.resource_id}</span>}
                      </>
                    ) : (
                      <span class="dim">Request</span>
                    ),
                },
                {
                  label: 'Outcome',
                  cell: (r) => (
                    <>
                      {outcomeOf(r.outcome)}
                      {r.duration_ms != null && <span class="dim"> {count(r.duration_ms)} ms</span>}
                    </>
                  ),
                },
                {
                  label: 'App',
                  wrap: true,
                  cell: (r) => (
                    <>
                      {r.app_id ?? <span class="dim">Console</span>}
                      {r.release && <code class="dim"> {r.release}</code>}
                    </>
                  ),
                },
                { label: 'Billing', cell: (r) => billing(r.billing_state) || <span class="dim">Not paid</span> },
                { label: 'When', cell: (r) => <Time value={r.started_at} /> },
                { label: 'Request', cell: (r) => <code title={r.id}>{short(r.id)}</code> },
              ]}
            />
          )}
          {pager(nextCursor(page))}
        </>
      )}
    </Show>
  );
}

export function AuditTable() {
  const { load, reload, pager } = usePaged<AuditEvent>('/admin/audit', {}, 50);
  const [people] = useLoad('audit-people', (signal) => requestAll<Principal>('/admin/principals', { signal }));
  const all = people.status === 'ok' ? people.data.items : [];
  const many = manyIssuers(all);
  const names = new Map(all.map((p) => [p.id, personLabel(p, many)]));
  return (
    <Show load={load} label="Loading audit events" retry={reload}>
      {(page) => (
        <>
          {page.items.length === 0 ? (
            <Empty>
              <p>No audit events in the retention window.</p>
            </Empty>
          ) : (
            <DataTable
              label="Audit events table"
              rows={page.items}
              rowKey={(a) => String(a.id)}
              columns={[
                {
                  label: 'Action',
                  head: true,
                  cell: (a) => (
                    <>
                      {auditLabel(a.action)} <code class="dim">{a.action}</code>
                    </>
                  ),
                },
                {
                  label: 'Target',
                  cell: (a) => (
                    <>
                      <span class="dim">{a.target_kind}</span> <code>{a.target_id}</code>
                    </>
                  ),
                },
                {
                  label: 'Who',
                  cell: (a) => (a.actor ? <span title={a.actor}>{names.get(a.actor) ?? short(a.actor)}</span> : 'System'),
                },
                { label: 'Outcome', cell: (a) => outcomeBadge(a.outcome) },
                { label: 'When', cell: (a) => <Time value={a.at} /> },
                { label: 'Request', cell: (a) => <code title={a.request_id ?? ''}>{short(a.request_id)}</code> },
              ]}
            />
          )}
          {pager(nextCursor(page))}
        </>
      )}
    </Show>
  );
}
