import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import type { App, GuardrailAction, GuardrailPolicy, GuardrailStage, PiiKind } from '../lib/types.ts';
import { SubmitButton } from '../components/Controls.tsx';
import { ActionStatus, useFieldFeedback } from '../components/State.tsx';
import { AuditHistoryLink } from './AuditTable.tsx';
import { buildGuardrailBody } from './guardrailBody.ts';

const ALL_PII: Array<{ id: PiiKind; label: string }> = [
  { id: 'ssn', label: 'SSN' },
  { id: 'credit_card', label: 'Credit card (Luhn)' },
  { id: 'email', label: 'Email' },
  { id: 'phone', label: 'Phone' },
  { id: 'secret_key', label: 'API / AWS secrets' },
];

export function GuardrailPolicyForm({ apps, reloadAll }: { apps: App[]; reloadAll: () => void }) {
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

  const togglePii = (kind: PiiKind, checked: boolean) => {
    setPiiKinds((prev) => (checked ? [...new Set([...prev, kind])] : prev.filter((k) => k !== kind)));
  };

  const fields = useFieldFeedback(createState);
  const regexRule = `/rules/${Number(piiKinds.length > 0) + Number(promptInjection)}`;
  return (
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
            <input {...fields.props('id')} value={id} onInput={(e) => setId(e.currentTarget.value)} placeholder="pii-input-guard" required />
            {fields.error('id')}
          </label>
          <label class="field">
            <span>Display name</span>
            <input
              {...fields.props('display_name')}
              value={name}
              onInput={(e) => setName(e.currentTarget.value)}
              placeholder="PII input redaction"
              required
            />
            {fields.error('display_name')}
          </label>
          <label class="field">
            <span>App scope</span>
            <select {...fields.props('app_id')} value={appId} onChange={(e) => setAppId(e.currentTarget.value)}>
              <option value="">All apps (global)</option>
              {apps.map((a) => (
                <option key={a.id} value={a.id}>
                  {a.display_name} ({a.id})
                </option>
              ))}
            </select>
            {fields.error('app_id')}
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
            <input {...fields.props('priority')} value={priority} onInput={(e) => setPriority(e.currentTarget.value)} inputMode="numeric" />
            {fields.error('priority')}
          </label>
        </div>

        <fieldset {...fields.props('rules')} class="field">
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
          {fields.error('rules')}
        </fieldset>

        <div class="form-grid">
          <label class="field">
            <span>Custom regex name (optional)</span>
            <input {...fields.props(`${regexRule}/name`)} value={regexName} onInput={(e) => setRegexName(e.currentTarget.value)} placeholder="internal-id" />
            {fields.error(`${regexRule}/name`)}
          </label>
          <label class="field">
            <span>Custom regex pattern</span>
            <input
              {...fields.props(`${regexRule}/pattern`)}
              value={regexPattern}
              onInput={(e) => setRegexPattern(e.currentTarget.value)}
              placeholder="INT-\d{6}"
            />
            {fields.error(`${regexRule}/pattern`)}
          </label>
          <label class="field">
            <span>Redaction replacement</span>
            <input
              {...fields.props(`${regexRule}/replacement`)}
              value={regexReplacement}
              onInput={(e) => setRegexReplacement(e.currentTarget.value)}
              placeholder="[REDACTED]"
            />
            {fields.error(`${regexRule}/replacement`)}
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
              <input {...fields.props('/hit_limit/max_hits')} value={maxHits} onInput={(e) => setMaxHits(e.currentTarget.value)} inputMode="numeric" />
              {fields.error('/hit_limit/max_hits')}
            </label>
            <label class="field">
              <span>Window (minutes)</span>
              <input
                {...fields.props('/hit_limit/window_minutes')}
                value={windowMinutes}
                onInput={(e) => setWindowMinutes(e.currentTarget.value)}
                inputMode="numeric"
              />
              {fields.error('/hit_limit/window_minutes')}
            </label>
            <label class="field">
              <span>Lock duration (minutes)</span>
              <input {...fields.props('/hit_limit/lock_minutes')} value={lockMinutes} onInput={(e) => setLockMinutes(e.currentTarget.value)} inputMode="numeric" />
              {fields.error('/hit_limit/lock_minutes')}
            </label>
            <label class="field">
              <span>Lockout message</span>
              <input
                {...fields.props('/hit_limit/message')}
                value={lockMessage}
                onInput={(e) => setLockMessage(e.currentTarget.value)}
                placeholder="Account temporarily locked by safety policy"
              />
              {fields.error('/hit_limit/message')}
            </label>
          </div>
        )}

        {!built.ok && (id.trim() !== '' || name.trim() !== '') && <p class="small">{built.error}</p>}
        <ActionStatus state={createState} inline={[
            'id', 'display_name', 'app_id', 'priority', 'rules',
            ...(regexPattern ? [`${regexRule}/name`, `${regexRule}/pattern`, `${regexRule}/replacement`] : []),
            ...(enableHitLimit ? ['/hit_limit/max_hits', '/hit_limit/window_minutes', '/hit_limit/lock_minutes', '/hit_limit/message'] : []),
          ]}
          pending="Creating policy"
          success={(policy) => <p>Policy created. <AuditHistoryLink kind="guardrail_policy" id={policy.id} /></p>}
        />
        <div class="form-actions">
          <SubmitButton busy={createState.status === 'pending'} disabled={!built.ok}>
            Create policy
          </SubmitButton>
        </div>
      </form>
    </details>
  );
}
