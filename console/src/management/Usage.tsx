/**
 * Usage in the current budget period beside each app's allowance. Reserved and unresolved money
 * counts against the allowance until settled or reconciled, so it is shown, not hidden.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { count, dollars, when } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { Budget, Usage, UsageRow } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { Dialog } from '../components/Dialog.tsx';

function limitText(used: number, limit: number | null | undefined, fmt: (n: number) => string): string {
  return limit == null ? `${fmt(used)} (no limit)` : `${fmt(used)} of ${fmt(limit)}`;
}

export function UsagePanel() {
  const [usage, reload] = useLoad('usage', async (signal) => {
    const u = await request<Usage>('/admin/usage', { signal });
    const budgets = await Promise.all(
      u.data.apps.map((a) =>
        request<Budget>(`/admin/budgets/${encodeURIComponent(a.app_id)}`, { signal }).then(
          (b) => b.data,
          () => null,
        ),
      ),
    );
    return { data: { usage: u.data, budgets }, requestId: u.requestId };
  });
  const [editing, setEditing] = useState<{ row: UsageRow; budget: Budget | null } | null>(null);
  return (
    <Section title="Usage and allowances">
      <Show load={usage} label="Loading usage">
        {({ usage: u, budgets }) => (
          <>
            <p>
              Period {when(u.period.start)} to {when(u.period.end)}.
            </p>
            {u.apps.length === 0 ? (
              <Empty>
                <p>No usage recorded this period.</p>
              </Empty>
            ) : (
              <div class="table-wrap" role="region" aria-label="Usage by app table" tabIndex={0}>
                <table>
                  <thead>
                    <tr>
                      <th scope="col">App</th>
                      <th scope="col">Requests</th>
                      <th scope="col">Tokens in and out</th>
                      <th scope="col">Charged</th>
                      <th scope="col">Held</th>
                      <th scope="col">Allowance</th>
                    </tr>
                  </thead>
                  <tbody>
                    {u.apps.map((row, i) => {
                      const b = budgets[i] ?? null;
                      const spent = row.settled_micros + row.reserved_micros + row.unresolved_micros;
                      return (
                        <tr key={row.app_id}>
                          <th scope="row">{row.app_id}</th>
                          <td>{limitText(row.requests, b?.max_requests, count)}</td>
                          <td>
                            {limitText(row.input_tokens + row.output_tokens, b?.max_tokens, count)}
                            <span class="dim">
                              {' '}
                              ({count(row.input_tokens)} in, {count(row.output_tokens)} out)
                            </span>
                          </td>
                          <td>{dollars(row.settled_micros)}</td>
                          <td>
                            {dollars(row.reserved_micros)} reserved
                            {row.unresolved_micros > 0 && (
                              <>
                                , <strong>{dollars(row.unresolved_micros)} unresolved</strong>
                              </>
                            )}
                          </td>
                          <td class="actions">
                            <span>{b ? limitText(spent, b.max_cost_micros, dollars) : 'Not readable'}</span>
                            <button type="button" class="button button-small" onClick={() => setEditing({ row, budget: b })}>
                              Edit<span class="visually-hidden"> allowance for {row.app_id}</span>
                            </button>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </>
        )}
      </Show>
      <Dialog open={editing != null} title={`Allowance for ${editing?.row.app_id ?? ''}`} onClose={() => setEditing(null)}>
        {editing && (
          <BudgetForm
            appId={editing.row.app_id}
            budget={editing.budget}
            onDone={() => {
              setEditing(null);
              reload();
            }}
            onCancel={() => setEditing(null)}
          />
        )}
      </Dialog>
    </Section>
  );
}

const num = (v: FormDataEntryValue | null) => (v === null || String(v).trim() === '' ? null : Number(v));

function BudgetForm({
  appId,
  budget,
  onDone,
  onCancel,
}: {
  appId: string;
  budget: Budget | null;
  onDone: () => void;
  onCancel: () => void;
}) {
  const [state, run] = useAction(
    (body: Budget) => request<Budget>(`/admin/budgets/${encodeURIComponent(appId)}`, { method: 'PUT', body }),
    onDone,
  );
  return (
    <form
      class="form"
      onSubmit={(e) => {
        e.preventDefault();
        const f = new FormData(e.currentTarget);
        const dollarsValue = num(f.get('max_cost'));
        void run({
          app_id: appId,
          max_requests: num(f.get('max_requests')),
          max_concurrency: num(f.get('max_concurrency')),
          max_tokens: num(f.get('max_tokens')),
          max_cost_micros: dollarsValue == null ? null : Math.round(dollarsValue * 1_000_000),
        });
      }}
    >
      <p class="small">Leave a field blank for no limit. Changes apply to new requests.</p>
      <label class="field">
        <span>Requests per period</span>
        <input name="max_requests" type="number" min={0} step={1} defaultValue={budget?.max_requests?.toString() ?? ''} />
      </label>
      <label class="field">
        <span>Concurrent requests</span>
        <input name="max_concurrency" type="number" min={0} step={1} defaultValue={budget?.max_concurrency?.toString() ?? ''} />
      </label>
      <label class="field">
        <span>Model tokens per period</span>
        <input name="max_tokens" type="number" min={0} step={1} defaultValue={budget?.max_tokens?.toString() ?? ''} />
      </label>
      <label class="field">
        <span>Spending per period, US dollars</span>
        <input
          name="max_cost"
          type="number"
          min={0}
          step={0.01}
          inputMode="decimal"
          defaultValue={budget?.max_cost_micros == null ? '' : String(budget.max_cost_micros / 1_000_000)}
        />
      </label>
      <ActionStatus state={state} pending="Saving" />
      <div class="form-actions">
        <button type="submit" class="button button-primary" disabled={state.status === 'pending'}>
          Save allowance
        </button>
        <button type="button" class="button" onClick={onCancel}>
          Cancel
        </button>
      </div>
    </form>
  );
}
