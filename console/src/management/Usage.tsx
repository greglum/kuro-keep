/**
 * Usage in the current budget period beside each app's allowance. Admission counts open and
 * unresolved estimates against the token and spending limits until they settle. Open and unresolved
 * tokens are shown here; a charged amount is only what settled. The allowance form opens in place under the table.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request, type Page as ListPage } from '../lib/api.ts';
import { count, dollars } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { Budget, UsageBreakdown, UsageRow } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';
import { DataTable } from '../components/Table.tsx';
import { FormActions } from '../components/Controls.tsx';
import { budgetBody, exactDollars, MAX_COST_DOLLARS } from './accountingBody.ts';
import { heldCostLabel, LIST_LIMIT, tokensUsed } from './overviewSummary.ts';
import { PrincipalBudgets } from './PrincipalBudgets.tsx';

const of = (used: string, limit: string | null) => (limit == null ? `${used} (no limit)` : `${used} of ${limit}`);

export function loadUsage(signal: AbortSignal) {
  return request<ListPage<UsageRow>>('/admin/usage', { signal });
}

function formatMs(ms: number | null | undefined): string {
  return ms == null ? '-' : `${count(ms)} ms`;
}

export function UsagePanel() {
  const [usage, reload] = useLoad('usage', loadUsage);
  const [windowDays, setWindowDays] = useState<7 | 30 | 90>(30);
  const [filterApp, setFilterApp] = useState('');
  const breakdownKey = `usage-breakdown:${windowDays}:${filterApp ? `app:${filterApp}` : 'all'}`;
  const [breakdown, reloadBreakdown] = useLoad(breakdownKey, (signal) =>
    request<UsageBreakdown>('/admin/usage/breakdown', {
      signal,
      query: { days: windowDays, app_id: filterApp || undefined },
    }),
  );
  const [editing, setEditing] = useState<UsageRow | null>(null);
  const [saved, setSaved] = useState('');
  const appIds = usage.status === 'ok' ? usage.data.items.map((r) => r.app_id) : [];
  return (
    <>
      <Section title="Usage and allowances" panel={false}>
        <Announce text={saved} />
        <Show load={usage} label="Loading usage" retry={reload}>
          {(page) => (
            <>
              <p class="small">
                Monthly periods, in UTC. Open and unresolved estimates count against the token and spending limits until
                they settle.
              </p>
              {page.items.length === 0 ? (
                <Empty>
                  <p>No apps to show.</p>
                </Empty>
              ) : (
                <>
                  <DataTable
                    label="Usage by app table"
                    rows={page.items}
                    rowKey={(r) => r.app_id}
                    columns={[
                      { label: 'App', head: true, cell: (r) => r.app_id },
                      {
                        label: 'Charged',
                        cell: (r) => {
                          const held = heldCostLabel(r.held_cost_micros);
                          return (
                            <>
                              {of(
                                dollars(r.settled_cost_micros),
                                r.cost_limit_micros == null ? null : dollars(r.cost_limit_micros),
                              )}
                              {held && <span class="dim"> ({held})</span>}
                            </>
                          );
                        },
                      },
                      {
                        label: 'Tokens',
                        cell: (r) => (
                          <>
                            {of(count(tokensUsed(r)), r.token_limit == null ? null : count(r.token_limit))}
                            {(r.open_tokens > 0 || r.unresolved_tokens > 0) && (
                              <span class="dim">
                                {' '}
                                ({count(r.settled_tokens)} settled, {count(r.open_tokens)} open, {count(r.unresolved_tokens)}{' '}
                                unresolved)
                              </span>
                            )}
                          </>
                        ),
                      },
                      {
                        label: 'Unresolved',
                        cell: (r) =>
                          r.unresolved_count > 0 ? <strong>{count(r.unresolved_count)}</strong> : <span class="dim">None</span>,
                      },
                      {
                        label: 'At once',
                        cell: (r) => (r.max_concurrent == null ? <span class="dim">No limit</span> : count(r.max_concurrent)),
                      },
                      {
                        label: 'Edit',
                        actions: true,
                        hiddenLabel: true,
                        cell: (r) => (
                          <button
                            type="button"
                            class="button button-small"
                            aria-expanded={editing?.app_id === r.app_id}
                            aria-controls="allowance-form"
                            onClick={() => {
                              setSaved('');
                              setEditing(editing?.app_id === r.app_id ? null : r);
                            }}
                          >
                            Edit allowance<span class="visually-hidden"> for {r.app_id}</span>
                          </button>
                        ),
                      },
                    ]}
                  />
                  {page.items.length >= LIST_LIMIT && (
                    <p class="small dim">Showing the first {LIST_LIMIT} apps (the endpoint limit).</p>
                  )}
                </>
              )}
            </>
          )}
        </Show>
        {editing && (
          <section class="panel" id="allowance-form" aria-labelledby="allowance-title">
            <h3 id="allowance-title">Allowance for {editing.app_id}</h3>
            <BudgetForm
              key={editing.app_id}
              row={editing}
              onDone={() => {
                setSaved(`Saved the allowance for ${editing.app_id}. It applies to new requests.`);
                setEditing(null);
                reload();
              }}
              onCancel={() => setEditing(null)}
            />
          </section>
        )}
      </Section>

      <PrincipalBudgets apps={appIds} />

      <Section title={`Usage breakdown (${windowDays} days)`} panel={false}>
        <div class="form form-grid">
          <label class="field">
            <span>Window</span>
            <select
              value={String(windowDays)}
              onChange={(e) => {
                const v = Number(e.currentTarget.value);
                if (v === 7 || v === 30 || v === 90) setWindowDays(v);
              }}
            >
              <option value="7">Last 7 days</option>
              <option value="30">Last 30 days</option>
              <option value="90">Last 90 days</option>
            </select>
          </label>
          <label class="field">
            <span>App</span>
            <select value={filterApp} onChange={(e) => setFilterApp(e.currentTarget.value)}>
              <option value="">All apps</option>
              {appIds.map((id) => (
                <option key={id} value={id}>
                  {id}
                </option>
              ))}
            </select>
          </label>
        </div>
        <p class="small">
          Prometheus text metrics for scraping are available at <code>/api/v1/admin/metrics</code> for operator sessions.
        </p>
        <Show load={breakdown} label="Loading model breakdown" retry={reloadBreakdown}>
          {(data) => (
            <>
              {data.summary && (
                <p class="small">
                  <strong>{count(data.summary.requests)}</strong> {data.summary.requests === 1 ? 'request' : 'requests'} ·{' '}
                  <strong>{count(data.summary.errors)}</strong> {data.summary.errors === 1 ? 'error' : 'errors'} · p50{' '}
                  <strong>{formatMs(data.summary.p50_ms)}</strong> · p95 <strong>{formatMs(data.summary.p95_ms)}</strong> ·{' '}
                  <strong>{count(data.summary.settled_tokens)}</strong> tokens ·{' '}
                  <strong>{dollars(data.summary.cost_micros)}</strong> charged.
                </p>
              )}
              {data.by_model.length === 0 ? (
                <Empty>
                  <p>No governed resource calls recorded in the last {data.window_days} days.</p>
                </Empty>
              ) : (
                <>
                  {data.by_model.length >= 100 && (
                    <p class="small dim">
                      Showing the top 100 resource operations.
                      {data.summary && ' The summary above covers the full window.'}
                    </p>
                  )}
                  <DataTable
                    label="Usage by model table"
                    rows={data.by_model}
                    rowKey={(r) => `${r.resource_id}:${r.operation}`}
                    columns={[
                    { label: 'Resource', head: true, cell: (r) => r.resource_id },
                    { label: 'Operation', cell: (r) => r.operation },
                    { label: 'Requests', cell: (r) => count(r.requests) },
                    { label: 'Errors', cell: (r) => (r.errors > 0 ? count(r.errors) : <span class="dim">0</span>) },
                    { label: 'p50', cell: (r) => formatMs(r.p50_ms) },
                    { label: 'p95', cell: (r) => formatMs(r.p95_ms) },
                    { label: 'Settled tokens', cell: (r) => count(r.settled_tokens) },
                    { label: 'Charged', cell: (r) => dollars(r.cost_micros) },
                  ]}
                />
                </>
              )}
            </>
          )}
        </Show>
      </Section>

      <Section title={`Daily activity (${windowDays} days, UTC)`} panel={false}>
        <Show load={breakdown} label="Loading daily activity" retry={reloadBreakdown}>
          {(data) =>
            !data.by_day || data.by_day.length === 0 ? (
              <Empty>
                <p>No daily activity recorded in the last {data.window_days} days.</p>
              </Empty>
            ) : (
              <DataTable
                label="Daily usage table"
                rows={data.by_day}
                rowKey={(r) => r.day}
                columns={[
                  { label: 'Day (UTC)', head: true, cell: (r) => r.day },
                  { label: 'Requests', cell: (r) => count(r.requests) },
                  { label: 'Errors', cell: (r) => (r.errors > 0 ? count(r.errors) : <span class="dim">0</span>) },
                  { label: 'Settled tokens', cell: (r) => count(r.settled_tokens) },
                  { label: 'Charged', cell: (r) => dollars(r.cost_micros) },
                ]}
              />
            )
          }
        </Show>
      </Section>

      <Section title={`Usage by API key (${windowDays} days)`} panel={false}>
        <Show load={breakdown} label="Loading API key breakdown" retry={reloadBreakdown}>
          {(data) =>
            data.by_key.length === 0 ? (
              <Empty>
                <p>No virtual API keys issued.</p>
              </Empty>
            ) : (
              <>
                {data.by_key.length >= 100 && <p class="small dim">Showing the top 100 API keys.</p>}
                <DataTable
                  label="Usage by API key table"
                  rows={data.by_key}
                  rowKey={(r) => r.key_id}
                  columns={[
                  {
                    label: 'Key',
                    head: true,
                    cell: (r) => (
                      <>
                        {r.name} <code>{r.key_prefix}</code>
                      </>
                    ),
                  },
                  { label: 'App', cell: (r) => r.app_id },
                  { label: 'Requests', cell: (r) => count(r.requests) },
                  { label: 'Errors', cell: (r) => (r.errors > 0 ? count(r.errors) : <span class="dim">0</span>) },
                  { label: 'p50', cell: (r) => formatMs(r.p50_ms) },
                  { label: 'p95', cell: (r) => formatMs(r.p95_ms) },
                  { label: 'Settled tokens', cell: (r) => count(r.settled_tokens) },
                  { label: 'Charged', cell: (r) => dollars(r.cost_micros) },
                ]}
              />
              </>
            )
          }
        </Show>
      </Section>
    </>
  );
}

function BudgetForm({ row, onDone, onCancel }: { row: UsageRow; onDone: () => void; onCancel: () => void }) {
  const firstRef = useRef<HTMLInputElement>(null);
  useEffect(() => firstRef.current?.focus(), []);
  const [state, run] = useAction(
    (body: Pick<Budget, 'token_limit' | 'cost_limit_micros' | 'max_concurrent'>) =>
      request<Budget>(`/admin/budgets/${encodeURIComponent(row.app_id)}`, { method: 'PUT', body }),
    onDone,
  );
  return (
    <form
      class="form form-grid-2"
      onSubmit={(e) => {
        e.preventDefault();
        void run(budgetBody(new FormData(e.currentTarget)));
      }}
    >
      <label class="field">
        <span>Model tokens per month</span>

        <input
          ref={firstRef}
          name="token_limit"
          type="number"
          min={0}
          max={Number.MAX_SAFE_INTEGER}
          step={1}
          required
          defaultValue={row.token_limit == null ? '' : String(row.token_limit)}
        />
      </label>
      <label class="field">
        <span>Spending per month, US dollars</span>
        <input
          name="cost"
          type="number"
          min={0}
          max={MAX_COST_DOLLARS}
          step="any"
          inputMode="decimal"
          defaultValue={row.cost_limit_micros == null ? '' : exactDollars(row.cost_limit_micros, '')}
          aria-describedby="cost-help"
        />
        <small id="cost-help">Blank for no spending limit.</small>
      </label>
      <label class="field">
        <span>Requests at once</span>
        <input
          name="max_concurrent"
          type="number"
          min={1}
          step={1}
          required
          defaultValue={row.max_concurrent == null ? '' : String(row.max_concurrent)}
        />
      </label>
      <ActionStatus state={state} pending="Saving" />
      <FormActions busy={state.status === 'pending'} onCancel={onCancel}>Save allowance</FormActions>
    </form>
  );
}
