/**
 * Resources -> Prompts: versioned prompt templates, immutable revisions, and variable render preview.
 */
import type { JSX } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { useAction, useLoad, type ActionState } from '../lib/hooks.ts';
import { asApiError } from '../lib/loadState.ts';
import type { App, PromptDetail, PromptRenderResult, PromptSummary } from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { InlineConfirm, SubmitButton, Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { buildPromptBody, buildRevisionBody, extractAllPlaceholders } from './promptBody.ts';

function detectAllVars(system: string, user: string): string[] {
  const res = extractAllPlaceholders(system, user);
  return res.ok ? res.names : [];
}

export function PromptsView({ nav }: { nav: JSX.Element }) {
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const selectedIdRef = useRef<string | null>(null);
  const renderSeqRef = useRef(0);
  const renderAbortRef = useRef<AbortController | null>(null);
  const [renderState, setRenderState] = useState<ActionState<PromptRenderResult>>({ status: 'idle' });
  useEffect(() => () => renderAbortRef.current?.abort(), []);
  const [id, setId] = useState('');
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [appId, setAppId] = useState('');
  const [tags, setTags] = useState('');
  const [sysTpl, setSysTpl] = useState('');
  const [usrTpl, setUsrTpl] = useState('');
  const [defaultModel, setDefaultModel] = useState('');
  const [defaultMaxTokens, setDefaultMaxTokens] = useState('');

  const [revSys, setRevSys] = useState('');
  const [revUsr, setRevUsr] = useState('');
  const [revModel, setRevModel] = useState('');
  const [revMaxTokens, setRevMaxTokens] = useState('');

  const [renderVars, setRenderVars] = useState<Record<string, string>>({});
  const [renderVer, setRenderVer] = useState('');
  const [rendered, setRendered] = useState<PromptRenderResult | null>(null);

  const [appsLoad] = useLoad('prompt-apps', (signal) => requestAll<App>('/admin/apps', { signal }));
  const apps = appsLoad.status === 'ok' ? appsLoad.data.items : [];

  const [listLoad, reloadList] = useLoad('prompts-list', (signal) =>
    request<{ items: PromptSummary[] }>('/admin/prompts', { signal, query: { limit: 200 } }),
  );
  const [detailLoad, reloadDetail] = useLoad<PromptDetail | null>(
    selectedId === null ? 'prompt-detail:empty' : `prompt-detail:id:${selectedId}`,
    (signal) =>
      selectedId
        ? request<PromptDetail>(`/admin/prompts/${encodeURIComponent(selectedId)}`, { signal }).then((r) => {
            if (selectedIdRef.current === selectedId) {
              const latest = r.data.revisions[0];
              if (latest) {
                setRevSys(latest.system_template);
                setRevUsr(latest.user_template);
                setRevModel(latest.default_model ?? '');
                setRevMaxTokens(latest.default_max_tokens != null ? String(latest.default_max_tokens) : '');
              }
            }
            return r;
          })
        : Promise.resolve({ data: null, requestId: '' }),
  );

  const builtCreate = buildPromptBody({
    id,
    display_name: name,
    description,
    app_id: appId,
    tags,
    system_template: sysTpl,
    user_template: usrTpl,
    default_model: defaultModel,
    default_max_tokens: defaultMaxTokens,
  });

  const builtRev = buildRevisionBody({
    system_template: revSys,
    user_template: revUsr,
    default_model: revModel,
    default_max_tokens: revMaxTokens,
  });

  const runRender = async (pid: string) => {
    if (renderAbortRef.current) return;
    const ctrl = new AbortController();
    renderAbortRef.current = ctrl;
    const seq = ++renderSeqRef.current;
    setRenderState({ status: 'pending' });
    try {
      const r = await request<PromptRenderResult>(`/admin/prompts/${encodeURIComponent(pid)}/render`, {
        method: 'POST',
        signal: ctrl.signal,
        body: {
          version: renderVer.trim() ? Number(renderVer.trim()) : null,
          variables: renderVars,
        },
      });
      if (ctrl.signal.aborted || selectedIdRef.current !== pid || renderSeqRef.current !== seq) return;
      setRendered(r.data);
      setRenderState({ status: 'ok', data: r.data, requestId: r.requestId });
    } catch (err) {
      if (ctrl.signal.aborted || selectedIdRef.current !== pid || renderSeqRef.current !== seq) return;
      setRenderState({ status: 'error', error: asApiError(err) });
    } finally {
      if (renderAbortRef.current === ctrl) renderAbortRef.current = null;
    }
  };

  const selectPrompt = (nextId: string | null) => {
    renderAbortRef.current?.abort();
    renderAbortRef.current = null;
    selectedIdRef.current = nextId;
    renderSeqRef.current += 1;
    setSelectedId(nextId);
    setRendered(null);
    setRenderVer('');
    setRenderVars({});
    setRenderState({ status: 'idle' });
  };

  const [createState, createPrompt, resetCreate] = useAction(
    (body: Record<string, unknown>) =>
      request<PromptDetail>('/admin/prompts', { method: 'POST', body }).then((r) => {
        setId('');
        setName('');
        setDescription('');
        setTags('');
        setSysTpl('');
        setUsrTpl('');
        selectPrompt(r.data.id);
        return r;
      }),
    reloadList,
  );
  const [reviseState, publishRev] = useAction(
    ({ pid, body }: { pid: string; body: Record<string, unknown> }) =>
      request<PromptDetail>(`/admin/prompts/${encodeURIComponent(pid)}`, { method: 'PUT', body }),
    (saved) => {
      reloadList();
      if (saved.id === selectedIdRef.current) reloadDetail();
    },
  );
  const [toggleState, togglePrompt] = useAction(
    ({ pid, enabled }: { pid: string; enabled: boolean }) =>
      request(`/admin/prompts/${encodeURIComponent(pid)}`, { method: 'PATCH', body: { enabled } }),
    reloadList,
  );
  const [deleteState, deletePrompt] = useAction(
    (pid: string) =>
      request(`/admin/prompts/${encodeURIComponent(pid)}`, { method: 'DELETE' }).then((r) => {
        if (selectedIdRef.current === pid) selectPrompt(null);
        return r;
      }),
    reloadList,
  );

  const detectedCreateVars = detectAllVars(sysTpl, usrTpl);

  return (
    <Page
      title="Prompts"
      intro={<p>Versioned system and user prompt templates scoped globally or per app, reusable over REST and /v1/*.</p>}
    >
      {nav}

      <Section title="Registered prompts" panel={false}>
        <ActionStatus state={toggleState} pending="Updating prompt" />
        <ActionStatus state={deleteState} pending="Deleting prompt" />
        <Show load={listLoad} label="Loading prompts" retry={reloadList}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No prompts created yet.</p>
              </Empty>
            ) : (
              <DataTable
                label="Prompts table"
                rows={page.items}
                rowKey={(p) => p.id}
                columns={[
                  {
                    label: 'Prompt',
                    head: true,
                    wrap: true,
                    cell: (p) => (
                      <>
                        {p.display_name} <code class="dim">{p.id}</code>
                      </>
                    ),
                  },
                  { label: 'Scope', cell: (p) => p.app_id ?? <span class="dim">Global</span> },
                  { label: 'Version', cell: (p) => <span class="badge">v{p.current_version}</span> },
                  {
                    label: 'Variables',
                    wrap: true,
                    cell: (p) =>
                      p.variables.length ? p.variables.map((v) => v.name).join(', ') : <span class="dim">None</span>,
                  },
                  { label: 'Default model', cell: (p) => p.default_model ?? <span class="dim">Caller</span> },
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
                          aria-pressed={selectedId === p.id}
                          onClick={() => selectPrompt(selectedId === p.id ? null : p.id)}
                        >
                          {selectedId === p.id ? 'Close' : 'Inspect / Edit'}
                          <span class="visually-hidden"> {p.id}</span>
                        </button>
                        <button
                          type="button"
                          class="button button-small"
                          onClick={() => void togglePrompt({ pid: p.id, enabled: !p.enabled })}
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
                          confirm="Delete prompt"
                          busy={deleteState.status === 'pending'}
                          onConfirm={() => void deletePrompt(p.id)}
                        >
                          Deletes {p.id} and all revisions.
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

      {selectedId && (
        <Section title={`Prompt ${selectedId}`}>
          <Show load={detailLoad} label="Loading prompt revisions" retry={reloadDetail}>
            {(detail) => {
              if (!detail || detail.id !== selectedId) {
                return <p class="state">Loading prompt revisions...</p>;
              }
              const activeVars = detail.revisions[0]?.variables ?? [];
              return (
                <>
                  <form
                    class="form"
                    onSubmit={(e) => {
                      e.preventDefault();
                      if (builtRev.ok) void publishRev({ pid: selectedId, body: builtRev.body });
                    }}
                  >
                    <p class="small">
                      Current version: <strong>v{detail.current_version}</strong>. Publishing creates immutable{' '}
                      <strong>v{detail.current_version + 1}</strong>.
                    </p>
                    <label class="field">
                      <span>System template</span>
                      <textarea rows={3} value={revSys} onInput={(e) => setRevSys(e.currentTarget.value)} />
                    </label>
                    <label class="field">
                      <span>User template</span>
                      <textarea rows={3} value={revUsr} onInput={(e) => setRevUsr(e.currentTarget.value)} />
                    </label>
                    <div class="form-grid">
                      <label class="field">
                        <span>Default model</span>
                        <input value={revModel} onInput={(e) => setRevModel(e.currentTarget.value)} />
                      </label>
                      <label class="field">
                        <span>Default max tokens</span>
                        <input
                          value={revMaxTokens}
                          onInput={(e) => setRevMaxTokens(e.currentTarget.value)}
                          inputMode="numeric"
                        />
                      </label>
                    </div>
                    {!builtRev.ok && <p class="small">{builtRev.error}</p>}
                    <ActionStatus state={reviseState} pending="Publishing revision" />
                    <div class="form-actions">
                      <SubmitButton busy={reviseState.status === 'pending'} disabled={!builtRev.ok}>
                        Publish v{detail.current_version + 1}
                      </SubmitButton>
                    </div>
                  </form>

                  <form
                    class="form card-form"
                    onSubmit={(e) => {
                      e.preventDefault();
                      void runRender(selectedId);
                    }}
                  >
                    <h3>Render preview</h3>
                    <div class="form-grid">
                      <label class="field">
                        <span>Version (blank = latest)</span>
                        <input
                          value={renderVer}
                          onInput={(e) => setRenderVer(e.currentTarget.value)}
                          inputMode="numeric"
                        />
                      </label>
                      {activeVars.map((v) => (
                        <label key={v.name} class="field">
                          <span>
                            {v.name} {v.required ? '(required)' : `(default: ${v.default ?? ''})`}
                          </span>
                          <input
                            value={renderVars[v.name] ?? ''}
                            onInput={(e) => setRenderVars((prev) => ({ ...prev, [v.name]: e.currentTarget.value }))}
                          />
                        </label>
                      ))}
                    </div>
                    <ActionStatus state={renderState} pending="Rendering" />
                    <div class="form-actions">
                      <SubmitButton busy={renderState.status === 'pending'}>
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

                  {detail.revisions.length > 0 && (
                    <p class="small">
                      History:{' '}
                      {detail.revisions.map((r) => (
                        <span key={r.version}>
                          <code>v{r.version}</code> (<Time value={r.created_at} />){' '}
                        </span>
                      ))}
                    </p>
                  )}
                </>
              );
            }}
          </Show>
        </Section>
      )}

      <details class="disclosure">
        <summary>Create prompt</summary>
        <form
          class="form"
          onSubmit={(e) => {
            e.preventDefault();
            if (builtCreate.ok) void createPrompt(builtCreate.body);
          }}
          onChange={() => {
            if (createState.status !== 'pending') resetCreate();
          }}
        >
          <div class="form-grid">
            <label class="field">
              <span>Prompt ID</span>
              <input value={id} onInput={(e) => setId(e.currentTarget.value)} placeholder="support-triage" required />
            </label>
            <label class="field">
              <span>Display name</span>
              <input value={name} onInput={(e) => setName(e.currentTarget.value)} placeholder="Support Triage" required />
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
              <span>Tags (comma-separated)</span>
              <input value={tags} onInput={(e) => setTags(e.currentTarget.value)} placeholder="support, prod" />
            </label>
            <label class="field">
              <span>Default model (optional)</span>
              <input value={defaultModel} onInput={(e) => setDefaultModel(e.currentTarget.value)} />
            </label>
            <label class="field">
              <span>Default max tokens (optional)</span>
              <input
                value={defaultMaxTokens}
                onInput={(e) => setDefaultMaxTokens(e.currentTarget.value)}
                inputMode="numeric"
              />
            </label>
          </div>
          <label class="field">
            <span>Description</span>
            <input value={description} onInput={(e) => setDescription(e.currentTarget.value)} />
          </label>
          <label class="field">
            <span>System template</span>
            <textarea
              rows={3}
              value={sysTpl}
              onInput={(e) => setSysTpl(e.currentTarget.value)}
              placeholder="You are a concise assistant for {{ product }}."
            />
          </label>
          <label class="field">
            <span>User template</span>
            <textarea
              rows={3}
              value={usrTpl}
              onInput={(e) => setUsrTpl(e.currentTarget.value)}
              placeholder="Answer question: {{ question }}"
            />
          </label>
          {detectedCreateVars.length > 0 && (
            <p class="small">Detected variables: {detectedCreateVars.join(', ')}</p>
          )}
          {!builtCreate.ok && (id.trim() !== '' || name.trim() !== '') && <p class="small">{builtCreate.error}</p>}
          <ActionStatus state={createState} pending="Creating prompt" />
          <div class="form-actions">
            <SubmitButton busy={createState.status === 'pending'} disabled={!builtCreate.ok}>
              Create prompt
            </SubmitButton>
          </div>
        </form>
      </details>
    </Page>
  );
}
