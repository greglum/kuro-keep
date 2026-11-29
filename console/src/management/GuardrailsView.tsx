/**
 * Operations -> Guardrails: policy rules, dry-run evaluation, rolling lockouts, and hit log.
 */
import { useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type {
  App,
  GuardrailAction,
  GuardrailEvalResult,
  GuardrailHit,
  GuardrailLock,
  GuardrailPolicy,
  GuardrailStage,
  PiiKind,
} from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { InlineConfirm, SubmitButton, Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { buildGuardrailBody, summarizeRules } from './guardrailBody.ts';

const ALL_PII: Array<{ id: PiiKind; label: string }> = [
  { id: 'ssn', label: 'SSN' },
  { id: 'credit_card', label: 'Credit card (Luhn)' },
  { id: 'email', label: 'Email' },
  { id: 'phone', label: 'Phone' },
  { id: 'secret_key', label: 'API / AWS secrets' },
];

export function GuardrailsView() {
  const [id, setId] = useState('');
  const [name, setName] = useState('');
  const [appId, setAppId] = useState('');
  const [stage, setStage] = useState<GuardrailStage>('both');
  const [action, setAction] = useState<GuardrailAction>('redact');
  const [priority, setPriority] = useState('100');
  const [piiKinds, setPiiKinds] = useState<PiiKind[]>(['ssn', 'credit_card']);
  const [promptInjection, setPromptInjection] = useState(false);
  const [regexName, setRegexName] = useState('');
  const [regexPattern, setRegexPattern] = useState('');
  const [regexReplacement, setRegexReplacement] = useState('');
  const [enableHitLimit, setEnableHitLimit] = useState(false);
  const [maxHits, setMaxHits] = useState('3');
  const [windowMinutes, setWindowMinutes] = useState('60');
  const [lockMinutes, setLockMinutes] = useState('60');
  const [lockMessage, setLockMessage] = useState('');

  const [evalApp, setEvalApp] = useState('');
  const [evalStage, setEvalStage] = useState<'input' | 'output'>('input');
  const [evalText, setEvalText] = useState('');
  const [evalResult, setEvalResult] = useState<GuardrailEvalResult | null>(null);

  const [appsLoad] = useLoad('guardrail-apps', (signal) => requestAll<App>('/admin/apps', { signal }));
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

  const built = buildGuardrailBody({
    id,
    display_name: name,
    app_id: appId,
    stage,
    action,
    priority,
    piiKinds,
    promptInjection,
    regexName,
    regexPattern,
    regexReplacement,
    enableHitLimit,
    maxHits,
    windowMinutes,
    lockMinutes,
    lockMessage,
  });

  const [createState, createPolicy, resetCreate] = useAction(
    (body: Record<string, unknown>) =>
      request<GuardrailPolicy>('/admin/guardrails', { method: 'POST', body }).then((r) => {
        setId('');
        setName('');
        setRegexPattern('');
        return r;
      }),
    reloadAll,
  );
  const [toggleState, togglePolicy] = useAction(
    ({ pid, enabled }: { pid: string; enabled: boolean }) =>
      request<GuardrailPolicy>(`/admin/guardrails/${encodeURIComponent(pid)}`, {
        method: 'PATCH',
        body: { enabled },
      }),
    reloadPolicies,
  );
  const [deleteState, deletePolicy] = useAction(
    (pid: string) => request(`/admin/guardrails/${encodeURIComponent(pid)}`, { method: 'DELETE' }),
    reloadAll,
  );
  const [clearState, clearLock] = useAction(
    (lockId: string) => request(`/admin/guardrails/locks/${encodeURIComponent(lockId)}`, { method: 'DELETE' }),
    reloadLocks,
  );
  const [evalState, runEval] = useAction(
    () =>
      request<GuardrailEvalResult>('/admin/guardrails/evaluate', {
        method: 'POST',
        body: { app_id: evalApp || null, stage: evalStage, text: evalText },
      }).then((r) => {
        setEvalResult(r.data);
        return r;
      }),
    () => {},
  );

  const togglePii = (kind: PiiKind, checked: boolean) => {
    setPiiKinds((prev) => (checked ? [...new Set([...prev, kind])] : prev.filter((k) => k !== kind)));
  };

  return (
    <>
      <Section title="Policies" panel={false}>
        <ActionStatus state={toggleState} pending="Updating policy" />
        <ActionStatus state={deleteState} pending="Deleting policy" />
        <Show load={policiesLoad} label="Loading guardrail policies" retry={reloadPolicies}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No guardrail policies configured.</p>
              </Empty>
            ) : (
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
                      <span class={p.enabled ? 'badge badge-ok' : 'badge'}>{p.enabled ? 'Enabled' : 'Disabled'}</span>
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
                          onClick={() => void togglePolicy({ pid: p.id, enabled: !p.enabled })}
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
                          Removes policy {p.id} and its hit history.
                        </InlineConfirm>
                      </span>
                    ),
                  },
                ]}
              />
            )
          }
        </Show>
      </Section>

      <details class="disclosure">
        <summary>Create guardrail policy</summary>
        <form
          class="form"
          onSubmit={(e) => {
            e.preventDefault();
            if (built.ok) void createPolicy(built.body);
          }}
          onChange={() => {
            if (createState.status !== 'pending') resetCreate();
          }}
        >
          <div class="form-grid">
            <label class="field">
              <span>Policy ID</span>
              <input value={id} onInput={(e) => setId(e.currentTarget.value)} placeholder="pii-input-guard" required />
            </label>
            <label class="field">
              <span>Display name</span>
              <input
                value={name}
                onInput={(e) => setName(e.currentTarget.value)}
                placeholder="PII input redaction"
                required
              />
            </label>
            <label class="field">
              <span>App scope</span>
              <select value={appId} onChange={(e) => setAppId(e.currentTarget.value)}>
                <option value="">All apps (global)</option>
                {apps.map((a) => (
                  <option key={a.id} value={a.id}>
                    {a.display_name} ({a.id})
                  </option>
                ))}
              </select>
            </label>
            <label class="field">
              <span>Stage</span>
              <select value={stage} onChange={(e) => setStage(e.currentTarget.value as GuardrailStage)}>
                <option value="input">Input</option>
                <option value="output">Output</option>
                <option value="both">Input and output</option>
              </select>
            </label>
            <label class="field">
              <span>Action</span>
              <select value={action} onChange={(e) => setAction(e.currentTarget.value as GuardrailAction)}>
                <option value="redact">Redact</option>
                <option value="block">Block</option>
                <option value="audit">Audit only</option>
              </select>
            </label>
            <label class="field">
              <span>Priority (lower runs first)</span>
              <input value={priority} onInput={(e) => setPriority(e.currentTarget.value)} inputMode="numeric" />
            </label>
          </div>

          <fieldset class="field">
            <legend>Built-in detectors</legend>
            <div class="check-group">
              {ALL_PII.map((k) => (
                <label class="check" key={k.id}>
                  <input
                    type="checkbox"
                    checked={piiKinds.includes(k.id)}
                    onChange={(e) => togglePii(k.id, e.currentTarget.checked)}
                  />
                  <span>{k.label}</span>
                </label>
              ))}
              <label class="check">
                <input
                  type="checkbox"
                  checked={promptInjection}
                  onChange={(e) => setPromptInjection(e.currentTarget.checked)}
                />
                <span>Prompt injection</span>
              </label>
            </div>
          </fieldset>

          <div class="form-grid">
            <label class="field">
              <span>Custom regex name (optional)</span>
              <input value={regexName} onInput={(e) => setRegexName(e.currentTarget.value)} placeholder="internal-id" />
            </label>
            <label class="field">
              <span>Custom regex pattern</span>
              <input
                value={regexPattern}
                onInput={(e) => setRegexPattern(e.currentTarget.value)}
                placeholder="INT-\d{6}"
              />
            </label>
            <label class="field">
              <span>Redaction replacement</span>
              <input
                value={regexReplacement}
                onInput={(e) => setRegexReplacement(e.currentTarget.value)}
                placeholder="[REDACTED]"
              />
            </label>
          </div>

          <label class="check">
            <input
              type="checkbox"
              checked={enableHitLimit}
              onChange={(e) => setEnableHitLimit(e.currentTarget.checked)}
            />
            <span>Lock caller out after repeated hits</span>
          </label>
          {enableHitLimit && (
            <div class="form-grid">
              <label class="field">
                <span>Max hits</span>
                <input value={maxHits} onInput={(e) => setMaxHits(e.currentTarget.value)} inputMode="numeric" />
              </label>
              <label class="field">
                <span>Window (minutes)</span>
                <input
                  value={windowMinutes}
                  onInput={(e) => setWindowMinutes(e.currentTarget.value)}
                  inputMode="numeric"
                />
              </label>
              <label class="field">
                <span>Lock duration (minutes)</span>
                <input value={lockMinutes} onInput={(e) => setLockMinutes(e.currentTarget.value)} inputMode="numeric" />
              </label>
              <label class="field">
                <span>Lockout message</span>
                <input
                  value={lockMessage}
                  onInput={(e) => setLockMessage(e.currentTarget.value)}
                  placeholder="Account temporarily locked by safety policy"
                />
              </label>
            </div>
          )}

          {!built.ok && (id.trim() !== '' || name.trim() !== '') && <p class="small">{built.error}</p>}
          <ActionStatus state={createState} pending="Creating policy" />
          <div class="form-actions">
            <SubmitButton busy={createState.status === 'pending'} disabled={!built.ok}>
              Create policy
            </SubmitButton>
          </div>
        </form>
      </details>

      <Section title="Test guardrails (dry run)">
        <form
          class="form"
          onSubmit={(e) => {
            e.preventDefault();
            if (evalText) void runEval();
          }}
        >
          <div class="form-grid">
            <label class="field">
              <span>App context</span>
              <select value={evalApp} onChange={(e) => setEvalApp(e.currentTarget.value)}>
                <option value="">Global only</option>
                {apps.map((a) => (
                  <option key={a.id} value={a.id}>
                    {a.id}
                  </option>
                ))}
              </select>
            </label>
            <label class="field">
              <span>Stage</span>
              <select value={evalStage} onChange={(e) => setEvalStage(e.currentTarget.value as 'input' | 'output')}>
                <option value="input">Input</option>
                <option value="output">Output</option>
              </select>
            </label>
          </div>
          <label class="field">
            <span>Sample text</span>
            <textarea
              rows={3}
              value={evalText}
              onInput={(e) => setEvalText(e.currentTarget.value)}
              placeholder="Paste text containing sample SSNs, emails, keys, or injection phrases"
            />
          </label>
          <ActionStatus state={evalState} pending="Evaluating" />
          <div class="form-actions">
            <SubmitButton busy={evalState.status === 'pending'} disabled={!evalText}>
              Run dry-run check
            </SubmitButton>
          </div>
        </form>
        {evalResult && (
          <div class="notice">
            <p>
              <span class={evalResult.blocked ? 'badge badge-bad' : evalResult.redacted ? 'badge' : 'badge badge-ok'}>
                {evalResult.blocked ? 'Blocked' : evalResult.redacted ? 'Redacted' : 'Allowed'}
              </span>
              {evalResult.block_message && <span> {evalResult.block_message}</span>}
            </p>
            <pre class="code-block">{evalResult.text}</pre>
            {evalResult.hits.length > 0 && (
              <p class="small">
                Hits: {evalResult.hits.map((h) => `${h.policy_id} (${h.rule_kind} x${h.match_count})`).join(', ')}
              </p>
            )}
          </div>
        )}
      </Section>

      <Section title="Active lockouts" panel={false}>
        <ActionStatus state={clearState} pending="Clearing lock" />
        <Show load={locksLoad} label="Loading lockouts" retry={reloadLocks}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No active caller lockouts.</p>
              </Empty>
            ) : (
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
                    cell: (l) => (
                      <button
                        type="button"
                        class="button button-small"
                        disabled={clearState.status === 'pending'}
                        onClick={() => void clearLock(l.id)}
                      >
                        Clear lock<span class="visually-hidden"> for {l.policy_id} on {l.app_id}</span>
                      </button>
                    ),
                  },
                ]}
              />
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
            )
          }
        </Show>
      </Section>
    </>
  );
}
