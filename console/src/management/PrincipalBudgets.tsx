/**
 * Per-principal monthly allowance overrides for an app. Operators can set tighter per-user token
 * and spending ceilings inside the app's overall monthly allowance and remove them at any time.
 */
import { useEffect, useState } from 'preact/hooks';
import { request, type Page as ListPage } from '../lib/api.ts';
import { count, dollars, manyIssuers, personLabel } from '../lib/format.ts';
import { useAction, useLoad, useLoadAll } from '../lib/hooks.ts';
import type { Principal, PrincipalBudgetRow } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { ActionStatus, Empty, ErrorNotice, Show, useFieldFeedback } from '../components/State.tsx';
import { DataTable } from '../components/Table.tsx';
import { InlineConfirm, SubmitButton } from '../components/Controls.tsx';
import { MAX_COST_DOLLARS, typedUsdToMicros } from './accountingBody.ts';
import { LIST_LIMIT } from './overviewSummary.ts';

const tokensUsed = (r: PrincipalBudgetRow) => r.settled_tokens + r.open_tokens + r.unresolved_tokens;

export function PrincipalBudgets({ apps }: { apps: string[] }) {
  const [appId, setAppId] = useState(apps[0] ?? '');
  const [principalId, setPrincipalId] = useState('');
  const [tokenLimit, setTokenLimit] = useState('100000');
  const [costUsd, setCostUsd] = useState('');

  useEffect(() => {
    if (apps.length > 0 && !apps.includes(appId)) {
      setAppId(apps[0] ?? '');
    }
  }, [apps, appId]);

  const [principals, reloadPeople] = useLoadAll<Principal>('principals-for-budgets', '/admin/principals');

  const [rows, reload] = useLoad<ListPage<PrincipalBudgetRow>>(
    appId === '' ? 'principal-budgets:empty' : `principal-budgets:app:${appId}`,
    (signal) =>
      appId
        ? request<ListPage<PrincipalBudgetRow>>(`/admin/budgets/${encodeURIComponent(appId)}/principals`, { signal })
        : Promise.resolve({ data: { items: [] }, requestId: '' }),
  );

  const [saveState, saveCap, resetSave] = useAction(
    (body: { principalId: string; token_limit: number; cost_limit_micros: number | null }) =>
      request(`/admin/budgets/${encodeURIComponent(appId)}/principals/${encodeURIComponent(body.principalId)}`, {
        method: 'PUT',
        body: { token_limit: body.token_limit, cost_limit_micros: body.cost_limit_micros },
      }),
    reload,
  );

  const [deleteState, removeCap] = useAction(
    (pid: string) =>
      request(`/admin/budgets/${encodeURIComponent(appId)}/principals/${encodeURIComponent(pid)}`, {
        method: 'DELETE',
      }),
    reload,
  );

  const fields = useFieldFeedback(saveState);
  if (apps.length === 0) return null;

  const people = principals.status === 'ok' ? principals.data.items : [];
  const many = manyIssuers(people);
  const parsedTokens = Number(tokenLimit.trim());
  const parsedUsd = costUsd.trim() === '' ? null : Number(costUsd.trim());
  const canSave =
    Boolean(appId && principalId) &&
    Number.isSafeInteger(parsedTokens) &&
    parsedTokens >= 0 &&
    (parsedUsd == null || (parsedUsd >= 0 && parsedUsd <= MAX_COST_DOLLARS));

  return (
    <Section title="Per-user monthly allowances" panel={false}>
      <div class="stack">
        <div class="panel">
          <p class="small">
            Optional per-person monthly caps enforced inside the app allowance. Users without an override share the app limit.
          </p>
          {principals.status === 'error' && <ErrorNotice error={principals.error} retry={reloadPeople} />}
          {principals.status === 'ok' && principals.data.truncated && (
            <p class="notice notice-warn">Only the loaded portion is shown: the console reads at most 10,000 people.</p>
          )}
          <form
            class="form"
            onSubmit={(e) => {
              e.preventDefault();
              if (!canSave) return;
              void saveCap({
                principalId,
                token_limit: parsedTokens,
                cost_limit_micros: parsedUsd == null ? null : typedUsdToMicros(costUsd.trim()),
              });
            }}
            onChange={() => {
              if (saveState.status !== 'pending') resetSave();
            }}
          >
            <div class="form-grid-2">
              <label class="field">
                <span>App</span>
                <select {...fields.props('app_id')} value={appId} onChange={(e) => setAppId(e.currentTarget.value)}>
                  {apps.map((id) => (
                    <option key={id} value={id}>
                      {id}
                    </option>
                  ))}
                </select>
                {fields.error('app_id')}
              </label>
              <label class="field">
                <span>Person</span>
                <select
                  value={principalId}
                  onChange={(e) => setPrincipalId(e.currentTarget.value)}
                  disabled={principals.status !== 'ok'}
                  required
                >
                  <option value="">Choose a person</option>
                  {people.map((p) => (
                    <option key={p.id} value={p.id}>
                      {personLabel(p, many)}
                    </option>
                  ))}
                </select>
              </label>
              <label class="field">
                <span>Tokens per month</span>
                <input
                  type="number"
                  min={0}
                  max={Number.MAX_SAFE_INTEGER}
                  step={1}
                  required
                  value={tokenLimit}
                  onInput={(e) => setTokenLimit(e.currentTarget.value)}
                />
              </label>
              <label class="field">
                <span>Spending per month, USD (optional)</span>
                <input
                  type="number"
                  min={0}
                  max={MAX_COST_DOLLARS}
                  step="0.01"
                  inputMode="decimal"
                  placeholder="No spend cap"
                  value={costUsd}
                  onInput={(e) => setCostUsd(e.currentTarget.value)}
                />
              </label>
            </div>
            <div class="form-actions">
              <SubmitButton busy={saveState.status === 'pending'} disabled={!canSave}>
                Save user allowance
              </SubmitButton>
            </div>
            <ActionStatus state={saveState} inline={['app_id']} pending="Saving user allowance" success={() => <p>Saved user allowance.</p>} />
          </form>
        </div>
        <ActionStatus state={deleteState} pending="Removing user allowance" />
        <Show load={rows} label="Loading per-user allowances" retry={reload}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No per-user overrides set for {appId}.</p>
              </Empty>
            ) : (
              <>
                <DataTable
                  label={`Per-user allowances for ${appId}`}
                  rows={page.items}
                  rowKey={(r) => r.principal_id}
                  columns={[
                    {
                      label: 'Person',
                      head: true,
                      cell: (r) =>
                        r.principal_display_name && r.principal_subject
                          ? `${r.principal_subject} · ${r.principal_display_name}`
                          : (r.principal_subject ?? r.principal_id),
                    },
                    {
                      label: 'Charged',
                      cell: (r) =>
                        r.cost_limit_micros == null
                          ? `${dollars(r.settled_cost_micros)} (no limit)`
                          : `${dollars(r.settled_cost_micros)} of ${dollars(r.cost_limit_micros)}`,
                    },
                    {
                      label: 'Tokens',
                      cell: (r) => `${count(tokensUsed(r))} of ${count(r.token_limit)}`,
                    },
                    {
                      label: 'Actions',
                      actions: true,
                      hiddenLabel: true,
                      cell: (r) => (
                        <InlineConfirm
                          label={
                            <>
                              Remove<span class="visually-hidden"> override for {r.principal_subject ?? r.principal_id}</span>
                            </>
                          }
                          confirm="Remove override"
                          busy={deleteState.status === 'pending'}
                          onConfirm={() => void removeCap(r.principal_id)}
                        >
                          This user falls back to the {appId} app allowance.
                        </InlineConfirm>
                      ),
                    },
                  ]}
                />
                {page.items.length >= LIST_LIMIT && (
                  <p class="small dim">Showing the first {LIST_LIMIT} per-user allowances (the endpoint limit).</p>
                )}
              </>
            )
          }
        </Show>
      </div>
    </Section>
  );
}
