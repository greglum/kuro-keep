/**
 * Workbench: one typed decision. The app view does not say which output contract a resource
 * has, so the result renders by its shape: text as a label, a number as a score, anything else as
 * JSON. Every value renders as text, never as markup.
 */
import { useState } from 'preact/hooks';
import { useAction } from '../lib/hooks.ts';
import { billing, count, dollars } from '../lib/format.ts';
import type { AppDecideOutput, AppResource, DecideResult } from '../lib/types.ts';
import { ActionStatus, Empty, RequestId, useFieldFeedback } from '../components/State.tsx';
import { SubmitButton, submitOnModEnter } from '../components/Controls.tsx';
import { ModelSelect } from './GeneratePanel.tsx';
import { runDecide } from './calls.ts';
import { decideMaxInputChars, exceedsInputChars } from './modelLimits.ts';

export function decideChoices(resources: AppResource[]): AppResource[] {
  return resources.filter((r) => r.kind === 'model' && r.operations.includes('model.decide'));
}

const INVALID = 'The model’s answer did not match the contract; it was still charged.';

type Kind = AppDecideOutput['kind'] | undefined;

/** The kind to render: the resource's contract when the server sent it, else the value's shape. */
function kindOf(kind: Kind, v: unknown): Kind {
  if (kind) return kind;
  if (typeof v === 'string') return 'label';
  if (typeof v === 'number') return 'score';
  return 'json';
}

/** Short text for the live region. */
function summary(v: unknown, kind: Kind): string {
  const k = kindOf(kind, v);
  if (k === 'label') return `Decision: ${String(v)}`;
  if (k === 'score') return `Score ${String(v)}`;
  return 'Decision returned as JSON';
}

function Result({ value, kind }: { value: unknown; kind: Kind }) {
  const k = kindOf(kind, value);
  if (k === 'label' && typeof value === 'string')
    return (
      <p class="decision">
        <span class="dim">Label</span> <span class="badge badge-ok decision-label">{value}</span>
      </p>
    );
  if (k === 'score' && typeof value === 'number') {
    const inRange = value >= 0 && value <= 1;
    return (
      <p class="decision">
        <span class="dim">Score</span> <strong class="decision-score">{value}</strong>
        {inRange && (
          <span class="gauge" aria-hidden="true">
            <span style={{ inlineSize: `${Math.max(2, value * 100)}%` }} />
          </span>
        )}
      </p>
    );
  }
  return (
    <>
      <p class="decision">
        <span class="dim">JSON</span>
      </p>
      <pre class="stream-text decision-json">{JSON.stringify(value, null, 2)}</pre>
    </>
  );
}

function Usage({ r }: { r: DecideResult }) {
  const u = r.usage;
  return (
    <dl class="facts facts-inline">
      <div>
        <dt>Billing</dt>
        <dd>{u.state ? billing(u.state) : 'Not reported. Check the request status.'}</dd>
      </div>
      {u.input_tokens != null && (
        <div>
          <dt>Tokens</dt>
          <dd>
            {count(u.input_tokens)} in, {count(u.output_tokens ?? 0)} out
            {u.cost_micros != null && `, ${dollars(u.cost_micros)}`}
          </dd>
        </div>
      )}
    </dl>
  );
}

export function DecidePanel({ resources }: { resources: AppResource[] }) {
  const models = decideChoices(resources);
  const [model, setModel] = useState(models[0]?.id ?? '');
  const [input, setInput] = useState('');
  const [context, setContext] = useState('');
  const [inputError, setInputError] = useState('');
  const [state, run] = useAction(runDecide);
  const fields = useFieldFeedback(state);
  if (models.length === 0)
    return (
      <Empty>
        <p>No decision model is granted to you through this app.</p>
      </Empty>
    );
  const selected = models.some((m) => m.id === model) ? model : (models[0]?.id ?? '');
  const resource = models.find((m) => m.id === selected);
  const kind = resource?.decide_output?.kind;
  const maxInputChars = decideMaxInputChars(resource);
  const invalid = state.status === 'error' && state.error.code === 'decision_invalid' ? state.error : null;
  return (
    <>
      <h2>Decide</h2>
      <p class="small">
        The model returns a label, a score or JSON, checked against the contract its operator set. Each run is a new paid call,
        and an answer that fails the check is still charged.
      </p>
      <form
        class="form"
        noValidate
        onSubmit={(e) => {
          e.preventDefault();
          const trimmedContext = context.trim();
          if (input.trim() === '') {
            setInputError('Enter input text before running a decision.');
            return;
          }
          if (exceedsInputChars([input, trimmedContext], maxInputChars)) {
            setInputError(`Input and context together must stay within ${count(maxInputChars)} characters.`);
            return;
          }
          setInputError('');
          void run(selected, input, trimmedContext);
        }}
      >
        <label class="field">
          <span>Input</span>
          <textarea
            {...fields.props('input', 'dec-keys dec-cap')}
            name="input"
            rows={4}
            required
            maxLength={maxInputChars}
            value={input}
            onInput={(e) => {
              setInput(e.currentTarget.value);
              if (inputError) setInputError('');
            }}
            onKeyDown={submitOnModEnter}
          />
          <small id="dec-keys">Ctrl+Enter or Command+Enter runs it.</small>
          {fields.error('input')}
        </label>
        <label class="field">
          <span>Context (optional)</span>
          <textarea
            name="context"
            rows={3}
            maxLength={maxInputChars}
            value={context}
            onInput={(e) => {
              setContext(e.currentTarget.value);
              if (inputError) setInputError('');
            }}
            onKeyDown={submitOnModEnter}
            aria-describedby="dec-cap"
          />
          <small>Background the model reads before the input.</small>
        </label>
        <p class="small" id="dec-cap">
          Input and context together can be at most {count(maxInputChars)} characters.
        </p>
        {inputError && (
          <p class="field-error" role="alert">
            {inputError}
          </p>
        )}
        <div class="form-row">
          <ModelSelect
            models={models}
            value={selected}
            onChange={(next) => {
              setModel(next);
              if (inputError) setInputError('');
            }}
          />
        </div>
        <div class="form-actions">
          <SubmitButton busy={state.status === 'pending'}>{state.status === 'pending' ? 'Deciding…' : 'Decide'}</SubmitButton>
        </div>
      </form>
      <div aria-live="polite">
        {invalid && (
          <div class="notice notice-warn">
            <p class="notice-title">{INVALID}</p>
            <p class="notice-meta">
              <span>
                Code <code>{invalid.code}</code>
              </span>
              <RequestId id={invalid.requestId} />
            </p>
          </div>
        )}
      </div>
      <ActionStatus
        state={invalid ? { status: 'idle' } : state} inline={['input']}
        pending="Deciding"
        announce={(r) => summary(r.result, kind)}
        success={(r) => (
          <>
            <Result value={r.result} kind={kind} />
            <Usage r={r} />
          </>
        )}
      />
    </>
  );
}
