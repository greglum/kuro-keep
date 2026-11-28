import { useState } from 'preact/hooks';
import type { AppResource, PromptRenderResult } from '../lib/types.ts';
import { Empty } from '../components/State.tsx';
import { SubmitButton, submitOnModEnter } from '../components/Controls.tsx';
import { PromptPicker } from './PromptPicker.tsx';
import { StreamView } from './StreamView.tsx';
import { useStream } from './useStream.ts';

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
}: {
  value?: string;
  onInput?: (next: string) => void;
} = {}) {
  return (
    <label class="field field-narrow">
      <span>Longest answer, in tokens</span>
      <input
        name="max_tokens"
        type="number"
        min={16}
        max={4096}
        step={1}
        {...(value !== undefined && onInput
          ? { value, onInput: (e) => onInput(e.currentTarget.value) }
          : { defaultValue: '512' })}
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
  const { s, start, cancel } = useStream();
  if (models.length === 0)
    return (
      <Empty>
        <p>No model is granted to you through this app.</p>
      </Empty>
    );
  const selected = models.some((m) => m.id === model) ? model : (models[0]?.id ?? '');
  const busy = s.phase === 'streaming';

  const applyRendered = (rendered: PromptRenderResult) => {
    setSystem(rendered.system ?? '');
    if (rendered.user != null) setPrompt(rendered.user);
    if (rendered.default_max_tokens != null) {
      setMaxTokens(String(Math.min(4096, Math.max(16, rendered.default_max_tokens))));
    }
    if (rendered.default_model && models.some((m) => m.id === rendered.default_model)) {
      setModel(rendered.default_model);
    }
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
          const tokens = Math.min(4096, Math.max(16, Number(maxTokens) || 512));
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
            maxLength={20000}
            value={system}
            onInput={(e) => setSystem(e.currentTarget.value)}
            placeholder="Optional instruction applied before your prompt"
          />
        </label>
        <label class="field">
          <span>Prompt</span>
          <textarea
            name="prompt"
            rows={5}
            required
            maxLength={20000}
            value={prompt}
            onInput={(e) => setPrompt(e.currentTarget.value)}
            onKeyDown={submitOnModEnter}
            aria-describedby="gen-keys"
          />
          <small id="gen-keys">Ctrl+Enter or Command+Enter runs it.</small>
        </label>
        <div class="form-row">
          <ModelSelect models={models} value={selected} onChange={setModel} />
          <MaxTokens value={maxTokens} onInput={setMaxTokens} />
        </div>
        <div class="form-actions">
          <SubmitButton busy={busy}>{busy ? 'Generating...' : 'Generate'}</SubmitButton>
          {busy && (
            <button class="button" type="button" onClick={cancel}>
              Stop
            </button>
          )}
        </div>
      </form>
      <StreamView s={s} label="Generated text" />
    </>
  );
}
