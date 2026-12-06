/**
 * Operations -> Guardrails: policy rules, dry-run evaluation, rolling lockouts, and hit log.
 */
import { request } from '../lib/api.ts';
import { useAction, useLoad, useLoadAll } from '../lib/hooks.ts';
import type { App, GuardrailHit, GuardrailLock, GuardrailPolicy } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { InlineConfirm, Time, StatusBadge } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { AuditHistoryLink } from './AuditTable.tsx';
import { summarizeRules } from './guardrailBody.ts';
import { GuardrailPolicyForm } from './GuardrailPolicyForm.tsx';
import { GuardrailDryRun } from './GuardrailDryRun.tsx';

export function GuardrailsView() {
  const [appsLoad] = useLoadAll<App>('guardrail-apps', '/admin/apps');
  const apps = appsLoad.status === 'ok' ? appsLoad.data.items : [];

  const [policiesLoad, reloadPolicies] = useLoad('guardrail-policies', (signal) =>
    request<{ items: GuardrailPolicy[] }>('/admin/guardrails', { signal, query: { limit: 200 } }),
  );
  const [locksLoad, reloadLocks] = useLoad('guardrail-locks', (signal) =>
    request<{ items: GuardrailLock[] }>('/admin/guardrails/locks', {
      signal,
      query: { active_only: 'true', limit: 200 },
    }),
  );
  const [hitsLoad, reloadHits] = useLoad('guardrail-hits', (signal) =>
    request<{ items: GuardrailHit[] }>('/admin/guardrails/hits', { signal, query: { limit: 50 } }),
  );

  const reloadAll = () => {
    reloadPolicies();
    reloadLocks();
    reloadHits();
  };

  const [toggleState, togglePolicy] = useAction(
    ({ pid, enabled }: { pid: string; enabled: boolean }) =>
      request<GuardrailPolicy>(`/admin/guardrails/${encodeURIComponent(pid)}`, {
        method: 'PATCH',
        body: { enabled },
      }),
    reloadPolicies,
  );
  const [deleteState, deletePolicy] = useAction(
    (pid: string) => request<{ id: string }>(`/admin/guardrails/${encodeURIComponent(pid)}`, { method: 'DELETE' }),
    reloadAll,
  );
  const [clearState, clearLock] = useAction(
    async (lockId: string, button: Element | null) => {
      const heading = button?.closest('section')?.querySelector<HTMLElement>('h2');
      const result = await request<GuardrailLock>(`/admin/guardrails/locks/${encodeURIComponent(lockId)}`, { method: 'DELETE' });
      if (document.activeElement === button) {
        heading?.focus({ preventScroll: true });
      }
      return result;
    },
    reloadLocks,
  );

  return (
    <>
      <Section title="Policies" panel={false}>
        <p class="small">Disabling a policy leaves its existing lockouts in place.</p>
        <ActionStatus state={toggleState} pending="Updating policy" />
        <ActionStatus
          state={deleteState}
          pending="Deleting policy"
          success={(policy) => <p>Policy deleted. <AuditHistoryLink kind="guardrail_policy" id={policy.id} /></p>}
        />
        <Show load={policiesLoad} label="Loading guardrail policies" retry={reloadPolicies}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No guardrail policies configured.</p>
              </Empty>
            ) : (
              <>
                {page.items.length >= 200 && <p class="small dim">Showing the first 200 guardrail policies (the endpoint limit).</p>}
                <DataTable
                  label="Guardrail policies table"
                  rows={page.items}
                  rowKey={(p) => p.id}
                  columns={[
                    {
                      label: 'Policy',
                      head: true,
                      wrap: true,
                      cell: (p) => (
                        <>
                          {p.display_name} <code class="dim">{p.id}</code>
                        </>
                      ),
                    },
                    { label: 'Scope', cell: (p) => p.app_id ?? <span class="dim">Global</span> },
                    {
                      label: 'Stage / Action',
                      cell: (p) => (
                        <>
                          <code>{p.stage}</code> / <code>{p.action}</code>
                        </>
                      ),
                    },
                    { label: 'Priority', cell: (p) => p.priority },
                    { label: 'Rules', wrap: true, cell: (p) => summarizeRules(p.rules) },
                    {
                      label: 'Lockout',
                      cell: (p) =>
                        p.hit_limit ? (
                          `${p.hit_limit.max_hits} / ${p.hit_limit.window_minutes}m → ${p.hit_limit.lock_minutes}m`
                        ) : (
                          <span class="dim">None</span>
                        ),
                    },
                    {
                      label: 'Status',
                      cell: (p) => (
                        <StatusBadge enabled={p.enabled} />
                      ),
                    },
                    {
                      label: 'Actions',
                      actions: true,
                      hiddenLabel: true,
                      cell: (p) => (
                        <span class="actions">
                          <button
                            type="button"
                            class="button button-small"
                            aria-disabled={toggleState.status === 'pending' || undefined}
                            onClick={() => {
                              if (toggleState.status === 'pending') return;
                              void togglePolicy({ pid: p.id, enabled: !p.enabled });
                            }}
                          >
                            {p.enabled ? 'Disable' : 'Enable'}
                            <span class="visually-hidden"> {p.id}</span>
                          </button>
                          <InlineConfirm
                            label={
                              <>
                                Delete<span class="visually-hidden"> {p.id}</span>
                              </>
                            }
                            confirm="Delete policy"
                            busy={deleteState.status === 'pending'}
                            onConfirm={() => void deletePolicy(p.id)}
                          >
                            Removes policy {p.id}, its hit history, and its lockouts.
                          </InlineConfirm>
                          <AuditHistoryLink kind="guardrail_policy" id={p.id} />
                        </span>
                      ),
                    },
                  ]}
                />
              </>
            )
          }
        </Show>
      </Section>

      <GuardrailPolicyForm apps={apps} reloadAll={reloadAll} />

      <GuardrailDryRun apps={apps} />

      <Section title="Active lockouts" panel={false}>
        <ActionStatus
          state={clearState}
          pending="Clearing lock"
          success={(lock) => <p>Lock cleared. <AuditHistoryLink kind="guardrail_lock" id={lock.id} /></p>}
        />
        <Show load={locksLoad} label="Loading lockouts" retry={reloadLocks}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No active caller lockouts.</p>
              </Empty>
            ) : (
              <>
                {page.items.length >= 200 && <p class="small dim">Showing the first 200 active lockouts (the endpoint limit).</p>}
                <DataTable
                  label="Active guardrail lockouts"
                  rows={page.items}
                  rowKey={(l) => l.id}
                  columns={[
                    { label: 'Policy', head: true, cell: (l) => <code>{l.policy_id}</code> },
                    { label: 'App', cell: (l) => l.app_id },
                    { label: 'Caller', cell: (l) => l.principal_subject ?? l.principal_id },
                    { label: 'Reason', wrap: true, cell: (l) => l.reason },
                    { label: 'Until', cell: (l) => <Time value={l.locked_until} /> },
                    {
                      label: 'Actions',
                      actions: true,
                      hiddenLabel: true,
                      cell: (l) => {
                        const name = (
                          <>
                            Clear lock
                            <span class="visually-hidden">
                              {' '}
                              for {l.policy_id} on {l.app_id}, caller {l.principal_subject ?? l.principal_id}
                            </span>
                          </>
                        );
                        return (
                          <span class="actions">
                            <InlineConfirm
                              label={name}
                              confirm={name}
                              busy={clearState.status === 'pending'}
                              onConfirm={() => void clearLock(l.id, document.activeElement)}
                            >
                              Clears only this lock. Other active locks for this caller on {l.app_id} still apply.
                            </InlineConfirm>
                            <AuditHistoryLink kind="guardrail_lock" id={l.id} />
                          </span>
                        );
                      },
                    },
                  ]}
                />
              </>
            )
          }
        </Show>
      </Section>

      <Section title="Recent guardrail hits" panel={false}>
        <Show load={hitsLoad} label="Loading guardrail hits" retry={reloadHits}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No guardrail hits recorded yet.</p>
              </Empty>
            ) : (
              <>
                {page.items.length >= 50 && <p class="small dim">Showing the latest 50 guardrail hits.</p>}
                <DataTable
                  label="Recent guardrail hits"
                  rows={page.items}
                  rowKey={(h) => h.id}
                  columns={[
                    { label: 'Policy', head: true, cell: (h) => <code>{h.policy_id}</code> },
                    { label: 'Rule', cell: (h) => <code>{h.rule_kind}</code> },
                    {
                      label: 'Stage / Action',
                      cell: (h) => (
                        <>
                          <code>{h.stage}</code> / <code>{h.action}</code>
                        </>
                      ),
                    },
                    { label: 'Matches', cell: (h) => h.match_count },
                    { label: 'App', cell: (h) => h.app_id },
                    { label: 'Caller', cell: (h) => h.principal_subject ?? h.principal_id },
                    { label: 'When', cell: (h) => <Time value={h.created_at} /> },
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
