/**
 * Request records, with live filters synchronized to audited
 * CSV exports. Only metadata is shown; the server never stores prompts, rows, documents, or
 * model text in these records.
 */
import { useRef, useState } from 'preact/hooks';
import {
  downloadCsv,
  nextCursor,
  request,
  type CsvDownloadResult,
  type Page as ListPage,
} from '../lib/api.ts';
import { billing, count, tail } from '../lib/format.ts';
import { useAction, useLoad, useLoadAll } from '../lib/hooks.ts';
import type { App, ModelRoute, RequestRecord, Resource } from '../lib/types.ts';
import { Time } from '../components/Controls.tsx';
import { useCursorPager } from '../components/CursorPager.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';
import { requestDetailHref } from './requestDiagnostics.ts';
import type { McpUpstream } from './mcpUpstreamBody.ts';
import {
  buildRequestsExportBody,
  buildRequestsQuery,
  EMPTY_REQUEST_FILTERS,
  EXPORT_WINDOWS,
  hasRequestFilters,
  recordsLoaderKey,
  REQUEST_OUTCOMES,
  requestOutcomeTone,
  requestResourceOptions,
  type ExportDays,
  type RequestFilters,
} from './recordFilters.ts';

export const LIMIT = 50;
export const EXPORT_LIMIT = 5000;

export function usePaged<T>(path: string, query: Record<string, string | number | undefined>) {
  const { cursor, resetPaging, pager: renderPager } = useCursorPager();
  const fullQuery = { ...query, limit: LIMIT, cursor };
  const key = recordsLoaderKey(path, fullQuery);
  const [load, reload] = useLoad(key, (signal) => request<ListPage<T>>(path, { signal, query: fullQuery }));
  const pager = (next: string | null | undefined) => renderPager(next, reload);
  return { load, reload, pager, resetPaging };
}

const OUTCOME_BADGES = { ok: 'badge-ok', neutral: 'badge-off', bad: 'badge-bad' };
const outcomeOf = (o: string) => (
  <span class={`badge ${OUTCOME_BADGES[requestOutcomeTone(o)]}`}>
    {o === 'ok' ? 'OK' : o.replace(/_/g, ' ')}
  </span>
);

export function exportNotice(r: CsvDownloadResult): string {
  return r.truncated
    ? `Downloaded ${r.filename} (latest rows up to the export cap; older rows were omitted).`
    : `Downloaded ${r.filename}.`;
}

export function parseDays(raw: string): ExportDays {
  const n = Number(raw);
  return n === 7 || n === 90 ? n : 30;
}

export function RequestsTable() {
  const [filters, setFilters] = useState<RequestFilters>(EMPTY_REQUEST_FILTERS);
  const [exportDays, setExportDays] = useState<ExportDays>(30);
  const appSelectRef = useRef<HTMLSelectElement | null>(null);
  const [appsLoad] = useLoadAll<App>('requests-filter-apps', '/admin/apps');
  const [resLoad] = useLoadAll<Resource>('requests-filter-resources', '/admin/resources');
  const [routesLoad] = useLoad('requests-filter-routes', (signal) =>
    request<{ items: ModelRoute[] }>('/admin/routes', { signal, query: { limit: 200 } }),
  );
  const [upstreamsLoad] = useLoadAll<McpUpstream>('requests-filter-mcp-upstreams', '/admin/mcp-upstreams');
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
  const routes = routesLoad.status === 'ok' ? routesLoad.data.items : [];
  const upstreams = upstreamsLoad.status === 'ok' ? upstreamsLoad.data.items : [];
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
              {requestResourceOptions(resources, upstreams, routes).map(({ value, label }) => (
                <option key={value} value={value}>
                  {label}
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
                  {
                    label: 'Request',
                    cell: (r) => (
                      <a href={requestDetailHref(r.id)} aria-label={`Request details for ${r.id}`}>
                        <code title={r.id}>{tail(r.id)}</code>
                      </a>
                    ),
                  },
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
