/**
 * Paged metadata tables: requests and audit events. Only metadata is shown; the server never
 * stores prompts, rows, documents or model text in these records.
 */
import { useState } from 'preact/hooks';
import { request, type Page as ListPage } from '../lib/api.ts';
import { billing, short, when } from '../lib/format.ts';
import { useLoad } from '../lib/hooks.ts';
import type { AuditEvent, RequestRecord } from '../lib/types.ts';
import { Empty, Show } from '../components/State.tsx';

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
      <button type="button" class="button button-small" onClick={reload}>
        Refresh
      </button>
    </div>
  );
  return { load, pager };
}

export function RequestsTable({ app, limit = 50, label }: { app?: string; limit?: number; label: string }) {
  const { load, pager } = usePaged<RequestRecord>('/admin/requests', { app }, limit);
  return (
    <Show load={load} label="Loading requests">
      {(page) => (
        <>
          {page.items.length === 0 ? (
            <Empty>
              <p>No requests recorded{app ? ` for ${app}` : ''} in the retention window.</p>
            </Empty>
          ) : (
            <div class="table-wrap" role="region" aria-label={`${label} table`} tabIndex={0}>
              <table>
                <thead>
                  <tr>
                    <th scope="col">Time</th>
                    <th scope="col">Request</th>
                    <th scope="col">App and release</th>
                    <th scope="col">Route</th>
                    <th scope="col">Status</th>
                    <th scope="col">Operation</th>
                    <th scope="col">Billing</th>
                  </tr>
                </thead>
                <tbody>
                  {page.items.map((r) => (
                    <tr key={r.id}>
                      <td>{when(r.at)}</td>
                      <th scope="row">
                        <code title={r.id}>{short(r.id)}</code>
                      </th>
                      <td>
                        {r.app_id ?? <span class="dim">management</span>}
                        {r.release && <code class="dim"> {r.release}</code>}
                      </td>
                      <td>
                        <code>{r.route}</code>
                      </td>
                      <td>
                        <span class={`badge ${r.status < 400 ? 'badge-ok' : r.status < 500 ? 'badge-off' : 'badge-bad'}`}>
                          {r.status}
                        </span>
                        {r.latency_ms != null && <span class="dim"> {r.latency_ms} ms</span>}
                      </td>
                      <td>
                        {r.operation && <code>{r.operation}</code>}
                        {r.resource_id && <span class="dim"> on {r.resource_id}</span>}
                      </td>
                      <td>{billing(r.billing_state)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
          {pager(page.next_cursor)}
        </>
      )}
    </Show>
  );
}

export function AuditTable() {
  const { load, pager } = usePaged<AuditEvent>('/admin/audit', {}, 50);
  return (
    <Show load={load} label="Loading audit events">
      {(page) => (
        <>
          {page.items.length === 0 ? (
            <Empty>
              <p>No audit events in the retention window.</p>
            </Empty>
          ) : (
            <div class="table-wrap" role="region" aria-label="Audit events table" tabIndex={0}>
              <table>
                <thead>
                  <tr>
                    <th scope="col">Time</th>
                    <th scope="col">Action</th>
                    <th scope="col">Target</th>
                    <th scope="col">Actor</th>
                    <th scope="col">Outcome</th>
                    <th scope="col">Request</th>
                  </tr>
                </thead>
                <tbody>
                  {page.items.map((a) => (
                    <tr key={a.id}>
                      <td>{when(a.at)}</td>
                      <th scope="row">
                        <code>{a.action}</code>
                      </th>
                      <td>
                        {a.target_kind} <code>{a.target_id}</code>
                      </td>
                      <td>
                        <code title={a.actor_principal ?? ''}>{short(a.actor_principal) || 'system'}</code>
                      </td>
                      <td>
                        <span
                          class={`badge ${a.outcome === 'success' ? 'badge-ok' : a.outcome === 'refused' ? 'badge-off' : 'badge-bad'}`}
                        >
                          {a.outcome === 'success' ? 'Succeeded' : a.outcome === 'refused' ? 'Refused' : 'Failed'}
                        </span>
                      </td>
                      <td>
                        <code title={a.request_id ?? ''}>{short(a.request_id)}</code>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
          {pager(page.next_cursor)}
        </>
      )}
    </Show>
  );
}
