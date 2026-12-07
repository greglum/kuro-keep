/**
 * Prompt Registry selector for Workbench text generation: lists prompts visible to this app,
 * captures scalar variables, and renders templates via `/_mw/api/v1/prompts/{id}/render`.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { PromptRenderResult, PromptSummary } from '../lib/types.ts';
import { ActionStatus, useFieldFeedback } from '../components/State.tsx';

const PROMPT_LIST_LIMIT = 200;

function initialVars(prompt: PromptSummary): Record<string, string> {
  const out: Record<string, string> = {};
  for (const v of prompt.variables) {
    out[v.name] = v.default ?? '';
  }
  return out;
}

export function PromptPicker({ onApply }: { onApply: (rendered: PromptRenderResult) => void }) {
  const [selectedId, setSelectedId] = useState('');
  const [vars, setVars] = useState<Record<string, string>>({});
  const [loaded] = useLoad('app-prompts', (signal) => request<{ items: PromptSummary[] }>('/prompts', { signal }));

  const items = loaded.status === 'ok' ? loaded.data.items : [];
  const active = items.find((p) => p.id === selectedId) ?? items[0];

  const [renderState, runRender, resetRender] = useAction(
    async (prompt: PromptSummary) => {
      const defaults = initialVars(prompt);
      const merged: Record<string, string> = {};
      for (const v of prompt.variables) {
        const val = vars[v.name] ?? defaults[v.name] ?? '';
        if (val !== '' || v.required) merged[v.name] = val;
      }
      const res = await request<PromptRenderResult>(`/prompts/${encodeURIComponent(prompt.id)}/render`, {
        method: 'POST',
        body: { variables: merged },
      });
      onApply(res.data);
      return res;
    },
  );

  const fields = useFieldFeedback(renderState);
  if (loaded.status !== 'ok' || items.length === 0 || !active) return null;
  const capped = items.length >= PROMPT_LIST_LIMIT;

  const choose = (nextId: string) => {
    setSelectedId(nextId);
    const found = items.find((p) => p.id === nextId);
    setVars(found ? initialVars(found) : {});
    if (renderState.status !== 'pending') resetRender();
  };

  return (
    <details class="disclosure">
      <summary>Load from Prompt Registry ({items.length}{capped ? '+' : ''})</summary>
      <div class="form">
        <label class="field">
          <span>Template</span>
          <select value={active.id} onChange={(e) => choose(e.currentTarget.value)}>
            {items.map((p) => (
              <option key={p.id} value={p.id}>
                {p.display_name} ({p.id} v{p.current_version})
              </option>
            ))}
          </select>
          {active.description && <small>{active.description}</small>}
        </label>
        {capped && <p class="small dim">Showing the first {PROMPT_LIST_LIMIT} prompts (the endpoint limit).</p>}
        {active.variables.length > 0 && (
          <div class="form-grid">
            {active.variables.map((v) => {
              const cur = vars[v.name] ?? v.default ?? '';
              return (
                <label class="field" key={`${active.id}-${v.name}`}>
                  <span>
                    {v.name}
                    {v.required ? (
                      <>
                        {' '}
                        <span class="dim">(required)</span>
                      </>
                    ) : null}
                  </span>
                  <input
                    {...fields.props(`/variables/${v.name}`)}
                    type="text"
                    value={cur}
                    placeholder={v.default ?? ''}
                    aria-required={v.required || undefined}
                    onInput={(e) => setVars((prev) => ({ ...prev, [v.name]: e.currentTarget.value }))}
                  />
                  {v.description && <small>{v.description}</small>}
                  {fields.error(`/variables/${v.name}`)}
                </label>
              );
            })}
          </div>
        )}
        <div class="form-actions">
          <button
            type="button"
            class="button button-small"
            aria-disabled={renderState.status === 'pending' || undefined}
            onClick={() => {
              if (renderState.status !== 'pending') void runRender(active);
            }}
          >
            {renderState.status === 'pending' ? 'Rendering…' : 'Apply prompt'}
          </button>
        </div>
        <ActionStatus state={renderState} inline={active.variables.map((v) => `/variables/${v.name}`)} pending="Rendering template" success={() => <p>Applied {active.id}.</p>} />
      </div>
    </details>
  );
}
