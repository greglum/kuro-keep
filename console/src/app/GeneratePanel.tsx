import { useState } from 'preact/hooks';
import type { AppResource } from '../lib/types.ts';
import { Empty } from '../components/State.tsx';
import { submitOnModEnter } from '../components/Controls.tsx';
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

export function MaxTokens() {
  return (
    <label class="field field-narrow">
      <span>Longest answer, in tokens</span>
      <input name="max_tokens" type="number" min={16} max={4096} step={1} defaultValue="512" />
    </label>
  );
}

export function GeneratePanel({ resources }: { resources: AppResource[] }) {
  const models = modelChoices(resources);
  const [model, setModel] = useState(models[0]?.id ?? '');
  const { s, start, cancel } = useStream();
  if (models.length === 0)
    return (
      <Empty>
        <p>No model is granted to you through this app.</p>
      </Empty>
    );
  const selected = models.some((m) => m.id === model) ? model : (models[0]?.id ?? '');
  const busy = s.phase === 'streaming';
  return (
    <>
      <h2>Generate text</h2>
      <p class="small">
        Each run is a new paid call. A stopped or broken answer is kept as it arrived; it is not resumed or retried.
      </p>
      <form
        class="form"
        onSubmit={(e) => {
          e.preventDefault();
          const f = new FormData(e.currentTarget);
          void start(selected, {
            messages: [{ role: 'user', content: String(f.get('prompt') ?? '') }],
            max_tokens: Number(f.get('max_tokens') ?? 512),
          });
        }}
      >
        <label class="field">
          <span>Prompt</span>
          <textarea name="prompt" rows={5} required maxLength={20000} onKeyDown={submitOnModEnter} aria-describedby="gen-keys" />
          <small id="gen-keys">Ctrl+Enter or ⌘+Enter runs it.</small>
        </label>
        <div class="form-row">
          <ModelSelect models={models} value={selected} onChange={setModel} />
          <MaxTokens />
        </div>
        <div class="form-actions">
          <button class="button button-primary" type="submit" disabled={busy}>
            {busy ? 'Generating…' : 'Generate'}
          </button>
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
