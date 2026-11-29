import { useId, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import type { App, GuardrailEvalResult } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { SubmitButton } from '../components/Controls.tsx';
import { ActionStatus, useFieldFeedback } from '../components/State.tsx';

export function GuardrailDryRun({ apps }: { apps: App[] }) {
  const [evalApp, setEvalApp] = useState('');
  const [evalStage, setEvalStage] = useState<'input' | 'output'>('input');
  const [evalText, setEvalText] = useState('');
  const [evalResult, setEvalResult] = useState<GuardrailEvalResult | null>(null);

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

  const fields = useFieldFeedback(evalState);
  const scopeHelpId = useId();
  const effectsHelpId = useId();
  return (
    <Section title="Test guardrails (dry run)">
      <p class="small" id={effectsHelpId}>
        A dry run writes no hits and does not check lockouts.
      </p>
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
            <select
              {...fields.props('app_id', scopeHelpId)}
              value={evalApp}
              onChange={(e) => setEvalApp(e.currentTarget.value)}
            >
              <option value="">No app (all scopes)</option>
              {apps.map((a) => (
                <option key={a.id} value={a.id}>
                  {a.id}
                </option>
              ))}
            </select>
            {fields.error('app_id')}
          </label>
          <label class="field">
            <span>Stage</span>
            <select value={evalStage} onChange={(e) => setEvalStage(e.currentTarget.value as 'input' | 'output')}>
              <option value="input">Input</option>
              <option value="output">Output</option>
            </select>
          </label>
        </div>
        <p class="small" id={scopeHelpId}>
          No app tests all enabled policies for this stage across every app scope. Choosing an app tests only the
          enabled global policies and that app's policies for this stage.
        </p>
        <label class="field">
          <span>Sample text</span>
          <textarea
            {...fields.props('text')}
            rows={3}
            value={evalText}
            onInput={(e) => setEvalText(e.currentTarget.value)}
            placeholder="Paste text containing sample SSNs, emails, keys, or injection phrases"
          />
          {fields.error('text')}
        </label>
        <ActionStatus state={evalState} inline={['app_id', 'text']} pending="Evaluating" />
        <div class="form-actions">
          <SubmitButton busy={evalState.status === 'pending'} disabled={!evalText} describedBy={effectsHelpId}>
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
  );
}
