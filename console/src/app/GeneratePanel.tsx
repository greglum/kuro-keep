import { useEffect, useState } from 'preact/hooks';
import { count } from '../lib/format.ts';
import type { AppResource, PromptRenderResult } from '../lib/types.ts';
import { Empty } from '../components/State.tsx';
import { SubmitButton, submitOnModEnter } from '../components/Controls.tsx';
import { PromptPicker } from './PromptPicker.tsx';
import { StopButton, StreamView } from './StreamView.tsx';
import { useStream } from './useStream.ts';
import { clampTokens, exceedsInputChars, modelLimits } from './modelLimits.ts';

export function modelChoices(resources: AppResource[]): AppResource[] {
  return resources.filter((r) => r.kind === 'model' && r.operations.includes('model.generate'));
}

export function ModelSelect({
  models,
  value,
  onChange,
}: {
  models: AppResource[];
  value: string;
  onChange: (id: string) => void;
}) {
  return (
    <label class="field">
      <span>Model</span>
      <select value={value} onChange={(e) => onChange(e.currentTarget.value)}>
        {models.map((m) => (
          <option key={m.id} value={m.id}>
            {m.display_name}
          </option>
        ))}
      </select>
    </label>
  );
}

export function MaxTokens({
  value,
  onInput,
  min = 1,
  max = 1024,
}: {
  value?: string;
  onInput?: (next: string) => void;
  min?: number;
  max?: number;
} = {}) {
  const clampDraft = (raw: string): string => {
    const trimmed = raw.trim();
    if (trimmed === '' || !Number.isSafeInteger(Number(trimmed))) return raw;
    return String(clampTokens(Number(trimmed), { minTokens: min, maxTokens: max }));
  };
  return (
    <label class="field field-narrow">
      <span>Longest answer, in tokens</span>
      <input
        name="max_tokens"
        type="number"
        min={min}
        max={max}
        step={1}
        {...(value !== undefined && onInput
          ? { value, onInput: (e) => onInput(clampDraft(e.currentTarget.value)) }
          : {
              defaultValue: String(Math.min(512, max)),
              onInput: (e) => {
                const next = clampDraft(e.currentTarget.value);
                if (next !== e.currentTarget.value) e.currentTarget.value = next;
              },
            })}
      />
    </label>
  );
}

export function GeneratePanel({ resources }: { resources: AppResource[] }) {
  const models = modelChoices(resources);
  const [model, setModel] = useState(models[0]?.id ?? '');
  const [system, setSystem] = useState('');
  const [prompt, setPrompt] = useState('');
  const [maxTokens, setMaxTokens] = useState('512');
  const [inputError, setInputError] = useState('');
  const { s, start, cancel } = useStream();
  const selected = models.some((m) => m.id === model) ? model : (models[0]?.id ?? '');
  const limits = modelLimits(models.find((m) => m.id === selected));
  const { minTokens, maxTokens: tokenMax, maxInputChars } = limits;
  useEffect(() => {
    setMaxTokens((current) => {
      const next = String(clampTokens(current, { minTokens, maxTokens: tokenMax }));
      return next === current ? current : next;
    });
  }, [minTokens, tokenMax]);
  if (models.length === 0)
    return (
      <Empty>
        <p>No model is granted to you through this app.</p>
      </Empty>
    );
  const busy = s.phase === 'streaming';

  const applyRendered = (rendered: PromptRenderResult) => {
    setSystem(rendered.system ?? '');
    if (rendered.user != null) setPrompt(rendered.user);
    const nextId =
      rendered.default_model && models.some((m) => m.id === rendered.default_model) ? rendered.default_model : selected;
    if (nextId !== model) setModel(nextId);
    if (rendered.default_max_tokens != null) {
      const nextLimits = modelLimits(models.find((m) => m.id === nextId));
      setMaxTokens(String(clampTokens(rendered.default_max_tokens, nextLimits)));
    }
    setInputError('');
  };

  return (
    <>
      <h2>Generate text</h2>
      <p class="small">
        Each run is a new paid call. A stopped or broken answer is kept as it arrived; it is not resumed or retried.
      </p>
      <PromptPicker onApply={applyRendered} />
      <form
        class="form"
        onSubmit={(e) => {
          e.preventDefault();
          if (exceedsInputChars([system, prompt], maxInputChars)) {
            setInputError(
              `System instruction and prompt together must stay within ${count(maxInputChars)} characters.`,
            );
            return;
          }
          setInputError('');
          const tokens = clampTokens(maxTokens, limits);
          void start(selected, {
            ...(system.trim() ? { system: system.trim() } : {}),
            messages: [{ role: 'user', content: prompt }],
            max_tokens: tokens,
          });
        }}
      >
        <label class="field">
          <span>System instruction (optional)</span>
          <textarea
            name="system"
            rows={2}
            maxLength={maxInputChars}
            value={system}
            onInput={(e) => {
              setSystem(e.currentTarget.value);
              if (inputError) setInputError('');
            }}
            placeholder="Optional instruction applied before your prompt"
            aria-describedby="gen-cap"
          />
        </label>
        <label class="field">
          <span>Prompt</span>
          <textarea
            name="prompt"
            rows={5}
            required
            maxLength={maxInputChars}
            value={prompt}
            onInput={(e) => {
              setPrompt(e.currentTarget.value);
              if (inputError) setInputError('');
            }}
            onKeyDown={submitOnModEnter}
            aria-describedby="gen-keys gen-cap"
          />
          <small id="gen-keys">Ctrl+Enter or Command+Enter runs it.</small>
        </label>
        <p class="small" id="gen-cap">
          System instruction and prompt together can be at most {count(maxInputChars)} characters.
        </p>
        {inputError && (
          <p class="field-error" role="alert">
            {inputError}
          </p>
        )}
        <div class="form-row">
          <ModelSelect models={models} value={selected} onChange={setModel} />
          <MaxTokens value={maxTokens} onInput={setMaxTokens} min={minTokens} max={tokenMax} />
        </div>
        <div class="form-actions">
          <SubmitButton busy={busy}>{busy ? 'Generating…' : 'Generate'}</SubmitButton>
          {busy && <StopButton onStop={cancel} />}
        </div>
      </form>
      <StreamView s={s} label="Generated text" />
    </>
  );
}
