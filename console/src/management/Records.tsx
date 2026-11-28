/**
 * Paged metadata tables: requests and audit events. Only metadata is shown; the server never
 * stores prompts, rows, documents or model text in these records.
 */
import { useState } from 'preact/hooks';
import { downloadCsv, nextCursor, request, requestAll, type CsvDownloadResult, type Page as ListPage } from '../lib/api.ts';
import { billing, count, manyIssuers, personLabel, short } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { AuditEvent, Principal, RequestRecord } from '../lib/types.ts';
import { Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';

function outcomeBadge(outcome: AuditEvent['outcome']) {
  return outcome === 'success' ? <span class="badge badge-ok">Succeeded</span> : <span class="badge badge-off">Refused</span>;
}

const LIMIT = 50;

function usePaged<T>(path: string) {
  const [cursors, setCursors] = useState<string[]>([]);
  const cursor = cursors[cursors.length - 1];
  const [load, reload] = useLoad(`${path}?c=${cursor ?? ''}`, (signal) =>
    request<ListPage<T>>(path, { signal, query: { limit: LIMIT, cursor } }),
  );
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

function exportNotice(r: CsvDownloadResult): string {
  return r.truncated
    ? `Downloaded ${r.filename} (latest rows up to the export cap; older rows were omitted).`
    : `Downloaded ${r.filename}.`;
}

export function RequestsTable() {
  const { load, reload, pager } = usePaged<RequestRecord>('/admin/requests');
  const [notice, setNotice] = useState('');
  const [exportState, runExport] = useAction(
    async () => {
      const r = await downloadCsv('/admin/requests/export', { days: 30, limit: 5000 }, 'kurogate-requests.csv');
      setNotice(exportNotice(r));
      return { data: r, requestId: r.requestId };
    },
  );
  return (
    <>
      <div class="form-actions">
        <button
          type="button"
          class="button button-small"
          disabled={exportState.status === 'pending'}
          onClick={() => {
            setNotice('');
            void runExport();
          }}
        >
          {exportState.status === 'pending' ? 'Exporting CSV' : 'Export CSV (30d)'}
        </button>
      </div>
      <Announce text={notice} />
      <ActionStatus state={exportState} pending="Preparing request CSV" />
      <Show load={load} label="Loading requests" retry={reload}>
      {(page) => (
        <>
          {page.items.length === 0 ? (
            <Empty>
              <p>No requests recorded in the retention window.</p>
            </Empty>
          ) : (
            <DataTable
              label="Requests table"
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
                      {r.api_key_prefix && (
                        <>
                          {' '}
                          <code title={r.api_key_id ?? ''}>{r.api_key_prefix}</code>
                        </>
                      )}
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
    </>
  );
}

export function AuditTable() {
  const { load, reload, pager } = usePaged<AuditEvent>('/admin/audit');
  const [people] = useLoad('audit-people', (signal) => requestAll<Principal>('/admin/principals', { signal }));
  const [notice, setNotice] = useState('');
  const [exportState, runExport] = useAction(
    async () => {
      const r = await downloadCsv('/admin/audit/export', { days: 30, limit: 5000 }, 'kurogate-audit.csv');
      setNotice(exportNotice(r));
      return { data: r, requestId: r.requestId };
    },
  );
  const all = people.status === 'ok' ? people.data.items : [];
  const many = manyIssuers(all);
  const names = new Map(all.map((p) => [p.id, personLabel(p, many)]));
  return (
    <>
      <div class="form-actions">
        <button
          type="button"
          class="button button-small"
          disabled={exportState.status === 'pending'}
          onClick={() => {
            setNotice('');
            void runExport();
          }}
        >
          {exportState.status === 'pending' ? 'Exporting CSV' : 'Export CSV (30d)'}
        </button>
      </div>
      <Announce text={notice} />
      <ActionStatus state={exportState} pending="Preparing audit CSV" />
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
                  cell: (a) => <code>{a.action}</code>,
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
    </>
  );
}
