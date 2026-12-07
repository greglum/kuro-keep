/**
 * Variable render preview form for a selected prompt template.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import type { ActionState } from '../lib/hooks.ts';
import { asApiError } from '../lib/loadState.ts';
import type { PromptRenderResult, PromptRevision } from '../lib/types.ts';
import { SubmitButton } from '../components/Controls.tsx';
import { ActionStatus, useFieldFeedback } from '../components/State.tsx';
import { setPromptVar } from '../app/promptPickerVars.ts';
import { buildRenderBody, resolveRenderTarget, type RenderTarget } from './promptBody.ts';

export function PromptRenderPreview({
  promptId,
  revisions,
}: {
  promptId: string;
  revisions: PromptRevision[] | null;
}) {
  const renderSeqRef = useRef(0);
  const renderAbortRef = useRef<AbortController | null>(null);
  const [renderState, setRenderState] = useState<ActionState<PromptRenderResult>>({ status: 'idle' });
  const [renderVars, setRenderVars] = useState<Record<string, string>>({});
  const [renderVer, setRenderVer] = useState('');
  const [rendered, setRendered] = useState<PromptRenderResult | null>(null);

  const fields = useFieldFeedback(renderState);
  useEffect(() => () => renderAbortRef.current?.abort(), []);

  if (!revisions) return null;

  const renderTarget = resolveRenderTarget(revisions, renderVer);
  const activeVars = renderTarget.revision?.variables ?? [];

  const runRender = async (target: RenderTarget) => {
    if (renderAbortRef.current || target.invalid) return;
    const ctrl = new AbortController();
    renderAbortRef.current = ctrl;
    const seq = ++renderSeqRef.current;
    setRenderState({ status: 'pending' });
    try {
      const r = await request<PromptRenderResult>(`/admin/prompts/${encodeURIComponent(promptId)}/render`, {
        method: 'POST',
        signal: ctrl.signal,
        body: buildRenderBody(target, renderVars),
      });
      if (ctrl.signal.aborted || renderSeqRef.current !== seq) return;
      setRendered(r.data);
      setRenderState({ status: 'ok', data: r.data, requestId: r.requestId });
    } catch (err) {
      if (ctrl.signal.aborted || renderSeqRef.current !== seq) return;
      setRenderState({ status: 'error', error: asApiError(err) });
    } finally {
      if (renderAbortRef.current === ctrl) renderAbortRef.current = null;
    }
  };

  return (
    <>
      <form
        class="form card-form"
        onSubmit={(e) => {
          e.preventDefault();
          void runRender(renderTarget);
        }}
      >
        <h3>Render preview</h3>
        <div class="form-grid">
          <label class="field">
            <span>Version (blank = latest)</span>
            <input
              {...fields.props('version')}
              value={renderVer}
              onInput={(e) => setRenderVer(e.currentTarget.value)}
              inputMode="numeric"
            />
            {fields.error('version')}
          </label>
          {activeVars.map((v) => (
            <label key={v.name} class="field">
              <span>
                {v.name}{' '}
                {v.default !== undefined && v.default !== null
                  ? `(default: ${v.default})`
                  : v.required
                    ? '(required)'
                    : '(optional)'}
              </span>
              <input
                {...fields.props(`/variables/${v.name}`)}
                value={Object.hasOwn(renderVars, v.name) ? (renderVars[v.name] ?? '') : ''}
                onInput={(e) => {
                  const nextVal = e.currentTarget.value;
                  setRenderVars((prev) => setPromptVar(prev, v.name, nextVal));
                }}
              />
              {fields.error(`/variables/${v.name}`)}
            </label>
          ))}
        </div>
        {renderTarget.invalid && <p class="small">Version must be a positive integer.</p>}
        <ActionStatus state={renderState} inline={['version', ...activeVars.map((v) => `/variables/${v.name}`)]} pending="Rendering" />
        <div class="form-actions">
          <SubmitButton busy={renderState.status === 'pending'} disabled={renderTarget.invalid}>
            Render prompt
          </SubmitButton>
        </div>
      </form>
      {rendered && (
        <div class="group">
          <p class="small">
            Rendered version <code>v{rendered.version}</code>
          </p>
          <dl class="facts">
            {rendered.system && (
              <div>
                <dt>System</dt>
                <dd>
                  <pre class="code-block">{rendered.system}</pre>
                </dd>
              </div>
            )}
            {rendered.user && (
              <div>
                <dt>User</dt>
                <dd>
                  <pre class="code-block">{rendered.user}</pre>
                </dd>
              </div>
            )}
          </dl>
        </div>
      )}
    </>
  );
}
