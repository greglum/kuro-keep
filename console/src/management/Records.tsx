/**
 * Paged metadata tables: requests and audit events, with live filters synchronized to audited
 * CSV exports. Only metadata is shown; the server never stores prompts, rows, documents, or
 * model text in these records.
 */
import { useRef, useState } from 'preact/hooks';
import {
  downloadCsv,
  nextCursor,
  request,
  requestAll,
  type CsvDownloadResult,
  type Page as ListPage,
} from '../lib/api.ts';
import { billing, count, manyIssuers, personLabel, short } from '../lib/format.ts';
import { useAction, useLoad, type Load } from '../lib/hooks.ts';
import type { App, AuditEvent, Principal, RequestRecord, Resource } from '../lib/types.ts';
import { Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';
import {
  AUDIT_TARGET_KINDS,
  buildAuditExportBody,
  buildAuditQuery,
  buildRequestsExportBody,
  buildRequestsQuery,
  EMPTY_AUDIT_FILTERS,
  EMPTY_REQUEST_FILTERS,
  EXPORT_WINDOWS,
  hasAuditFilters,
  hasRequestFilters,
  recordsLoaderKey,
  REQUEST_OUTCOMES,
  type AuditFilters,
  type ExportDays,
  type RequestFilters,
} from './recordFilters.ts';

function outcomeBadge(outcome: AuditEvent['outcome']) {
  return outcome === 'success' ? <span class="badge badge-ok">Succeeded</span> : <span class="badge badge-off">Refused</span>;
}

const LIMIT = 50;
const EXPORT_LIMIT = 5000;

function usePaged<T>(path: string, query: Record<string, string | number | undefined>) {
  const [cursors, setCursors] = useState<string[]>([]);
  const cursor = cursors[cursors.length - 1];
  const fullQuery = { ...query, limit: LIMIT, cursor };
  const key = recordsLoaderKey(path, fullQuery);
  const [rawLoad, reload] = useLoad<{ key: string; page: ListPage<T> }>(key, (signal) =>
    request<ListPage<T>>(path, { signal, query: fullQuery }).then((r) => ({
      data: { key, page: r.data },
      requestId: r.requestId,
    })),
  );
  // Never expose rows or an Older cursor from a prior filter key during the render before
  // useLoad's passive effect transitions the new key to loading.
  const load: Load<ListPage<T>> =
    rawLoad.status === 'ok'
      ? rawLoad.data.key === key
        ? { status: 'ok', data: rawLoad.data.page, requestId: rawLoad.requestId }
        : { status: 'loading' }
      : rawLoad;
  const resetPaging = () => setCursors([]);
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
  return { load, reload, pager, resetPaging };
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

function parseDays(raw: string): ExportDays {
  const n = Number(raw);
  return n === 7 || n === 90 ? n : 30;
}

export function RequestsTable() {
  const [filters, setFilters] = useState<RequestFilters>(EMPTY_REQUEST_FILTERS);
  const [exportDays, setExportDays] = useState<ExportDays>(30);
  const appSelectRef = useRef<HTMLSelectElement | null>(null);
  const [appsLoad] = useLoad('requests-filter-apps', (signal) => requestAll<App>('/admin/apps', { signal }));
  const [resLoad] = useLoad('requests-filter-resources', (signal) => requestAll<Resource>('/admin/resources', { signal }));
  const { load, reload, pager, resetPaging } = usePaged<RequestRecord>(
    '/admin/requests',
    buildRequestsQuery(filters, undefined, LIMIT),
  );
  const [notice, setNotice] = useState('');
  const [exportState, runExport] = useAction(async (body: Record<string, string | number>) => {
    const r = await downloadCsv('/admin/requests/export', body, 'kurokeep-requests.csv');
    setNotice(exportNotice(r));
    return { data: r, requestId: r.requestId };
  });

  const apps = appsLoad.status === 'ok' ? appsLoad.data.items : [];
  const resources = resLoad.status === 'ok' ? resLoad.data.items : [];
  const filtered = hasRequestFilters(filters);
  const update = (patch: Partial<RequestFilters>) => {
    setFilters((prev) => ({ ...prev, ...patch }));
    resetPaging();
    setNotice('');
  };

  return (
    <>
      <div class="form" role="search" aria-label="Filter requests">
        <div class="form-grid">
          <label class="field">
            <span>App</span>
            <select ref={appSelectRef} value={filters.app} onChange={(e) => update({ app: e.currentTarget.value })}>
              <option value="">All apps</option>
              {apps.map((a) => (
                <option key={a.id} value={a.id}>
                  {a.id}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            <span>Resource</span>
            <select value={filters.resource} onChange={(e) => update({ resource: e.currentTarget.value })}>
              <option value="">All resources</option>
              {resources.map((r) => (
                <option key={r.id} value={r.id}>
                  {r.id}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            <span>Outcome</span>
            <select value={filters.outcome} onChange={(e) => update({ outcome: e.currentTarget.value })}>
              <option value="">All outcomes</option>
              {REQUEST_OUTCOMES.map((o) => (
                <option key={o} value={o}>
                  {o === 'ok' ? 'OK' : o.replace(/_/g, ' ')}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            <span>Export window</span>
            <select value={String(exportDays)} onChange={(e) => setExportDays(parseDays(e.currentTarget.value))}>
              {EXPORT_WINDOWS.map((d) => (
                <option key={d} value={String(d)}>
                  Last {d} days
                </option>
              ))}
            </select>
          </label>
        </div>
        <div class="form-actions">
          <button
            type="button"
            class="button button-small"
            aria-disabled={exportState.status === 'pending' || undefined}
            onClick={() => {
              if (exportState.status === 'pending') return;
              setNotice('');
              void runExport(buildRequestsExportBody(filters, exportDays, EXPORT_LIMIT));
            }}
          >
            {exportState.status === 'pending'
              ? 'Exporting CSV'
              : filtered
                ? `Export filtered CSV (${exportDays}d)`
                : `Export CSV (${exportDays}d)`}
          </button>
          {filtered && (
            <button
              type="button"
              class="button button-small button-quiet"
              onClick={() => {
                setFilters(EMPTY_REQUEST_FILTERS);
                resetPaging();
                setNotice('');
                appSelectRef.current?.focus();
              }}
            >
              Clear filters
            </button>
          )}
        </div>
      </div>
      <Announce text={notice} />
      <ActionStatus state={exportState} pending="Preparing request CSV" />
      <Show load={load} label="Loading requests" retry={reload}>
        {(page) => (
          <>
            {page.items.length === 0 ? (
              <Empty>
                <p>
                  {filtered ? 'No requests match the current filters.' : 'No requests recorded in the retention window.'}
                </p>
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
  const [filters, setFilters] = useState<AuditFilters>(EMPTY_AUDIT_FILTERS);
  const [actionDraft, setActionDraft] = useState('');
  const [exportDays, setExportDays] = useState<ExportDays>(30);
  const outcomeSelectRef = useRef<HTMLSelectElement | null>(null);
  const actionInputRef = useRef<HTMLInputElement | null>(null);
  const { load, reload, pager, resetPaging } = usePaged<AuditEvent>(
    '/admin/audit',
    buildAuditQuery(filters, undefined, LIMIT),
  );
  const [people] = useLoad('audit-people', (signal) => requestAll<Principal>('/admin/principals', { signal }));
  const [notice, setNotice] = useState('');
  const [exportState, runExport] = useAction(async (body: Record<string, string | number>) => {
    const r = await downloadCsv('/admin/audit/export', body, 'kurokeep-audit.csv');
    setNotice(exportNotice(r));
    return { data: r, requestId: r.requestId };
  });

  const all = people.status === 'ok' ? people.data.items : [];
  const many = manyIssuers(all);
  const names = new Map(all.map((p) => [p.id, personLabel(p, many)]));
  const effectiveFilters: AuditFilters = { ...filters, action: actionDraft.trim() };
  const filtered = hasAuditFilters(filters);
  const exportFiltered = hasAuditFilters(effectiveFilters);
  const actionPending = actionDraft.trim() !== filters.action;

  const update = (patch: Partial<AuditFilters>) => {
    setFilters((prev) => ({ ...prev, ...patch }));
    resetPaging();
    setNotice('');
  };

  return (
    <>
      <form
        class="form"
        role="search"
        aria-label="Filter audit events"
        onSubmit={(e) => {
          e.preventDefault();
          update({ action: actionDraft.trim() });
          actionInputRef.current?.focus();
        }}
      >
        <div class="form-grid">
          <label class="field">
            <span>Outcome</span>
            <select
              ref={outcomeSelectRef}
              value={filters.outcome}
              onChange={(e) => update({ outcome: e.currentTarget.value })}
            >
              <option value="">All outcomes</option>
              <option value="success">Succeeded</option>
              <option value="refused">Refused</option>
            </select>
          </label>
          <label class="field">
            <span>Target kind</span>
            <select value={filters.targetKind} onChange={(e) => update({ targetKind: e.currentTarget.value })}>
              <option value="">All target kinds</option>
              {AUDIT_TARGET_KINDS.map((k) => (
                <option key={k} value={k}>
                  {k}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            <span>Who</span>
            <select value={filters.actor} onChange={(e) => update({ actor: e.currentTarget.value })}>
              <option value="">All actors</option>
              {all.map((p) => (
                <option key={p.id} value={p.id}>
                  {personLabel(p, many)}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            <span>Action</span>
            <input
              ref={actionInputRef}
              type="text"
              maxLength={128}
              placeholder="e.g. grant.create"
              value={actionDraft}
              onInput={(e) => setActionDraft(e.currentTarget.value)}
            />
          </label>
          <label class="field">
            <span>Export window</span>
            <select value={String(exportDays)} onChange={(e) => setExportDays(parseDays(e.currentTarget.value))}>
              {EXPORT_WINDOWS.map((d) => (
                <option key={d} value={String(d)}>
                  Last {d} days
                </option>
              ))}
            </select>
          </label>
        </div>
        <div class="form-actions">
          {actionPending && (
            <button type="submit" class="button button-small">
              Apply action filter
            </button>
          )}
          <button
            type="button"
            class="button button-small"
            aria-disabled={exportState.status === 'pending' || undefined}
            onClick={() => {
              if (exportState.status === 'pending') return;
              if (actionPending) update({ action: actionDraft.trim() });
              setNotice('');
              void runExport(buildAuditExportBody(effectiveFilters, exportDays, EXPORT_LIMIT));
            }}
          >
            {exportState.status === 'pending'
              ? 'Exporting CSV'
              : exportFiltered
                ? `Export filtered CSV (${exportDays}d)`
                : `Export CSV (${exportDays}d)`}
          </button>
          {(filtered || actionDraft.trim()) && (
            <button
              type="button"
              class="button button-small button-quiet"
              onClick={() => {
                setActionDraft('');
                setFilters(EMPTY_AUDIT_FILTERS);
                resetPaging();
                setNotice('');
                outcomeSelectRef.current?.focus();
              }}
            >
              Clear filters
            </button>
          )}
        </div>
      </form>
      <Announce text={notice} />
      <ActionStatus state={exportState} pending="Preparing audit CSV" />
      <Show load={load} label="Loading audit events" retry={reload}>
        {(page) => (
          <>
            {page.items.length === 0 ? (
              <Empty>
                <p>
                  {filtered ? 'No audit events match the current filters.' : 'No audit events in the retention window.'}
                </p>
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
