/**
 * Resources -> Prompts: versioned prompt templates, immutable revisions, and variable render preview.
 */
import type { JSX } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { useAction, useLoad, type ActionState } from '../lib/hooks.ts';
import { asApiError } from '../lib/loadState.ts';
import type {
  App,
  PromptDetail,
  PromptRenderResult,
  PromptRevision,
  PromptSummary,
  PromptVariable,
} from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { InlineConfirm, SubmitButton } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import {
  buildRenderBody,
  buildRevisionBody,
  extractAllPlaceholders,
  resolveRenderTarget,
  type RenderTarget,
} from './promptBody.ts';
import { CreatePromptForm } from './CreatePromptForm.tsx';
import { PromptRevisionHistory } from './PromptRevisionHistory.tsx';

interface RestoreNotice {
  version: number;
  nextVersion: number;
  count: number;
  seq: number;
}

function formatRestoreNotice(n: RestoreNotice): string {
  if (n.count <= 1) {
    return `Loaded v${n.version} into the editor. Review and publish to create v${n.nextVersion}.`;
  }
  return `Reloaded v${n.version} into the editor (${n.count}). Review and publish to create v${n.nextVersion}.`;
}

function placeholdersOf(rev: PromptRevision): string[] {
  const res = extractAllPlaceholders(rev.system_template, rev.user_template);
  return res.ok ? res.names : [];
}

export function PromptsView({ nav }: { nav: JSX.Element }) {
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const selectedIdRef = useRef<string | null>(null);
  const draftGenRef = useRef(0);
  const hydrateDraftForRef = useRef<{ promptId: string; gen: number } | null>(null);
  const publishSeqRef = useRef(0);
  const [reviseState, setReviseState] = useState<ActionState<PromptDetail>>({ status: 'idle' });

  const renderSeqRef = useRef(0);
  const renderAbortRef = useRef<AbortController | null>(null);
  const [renderState, setRenderState] = useState<ActionState<PromptRenderResult>>({ status: 'idle' });
  useEffect(() => () => renderAbortRef.current?.abort(), []);

  const [revSys, setRevSys] = useState('');
  const [revUsr, setRevUsr] = useState('');
  const [revModel, setRevModel] = useState('');
  const [revMaxTokens, setRevMaxTokens] = useState('');
  const [revBaseVars, setRevBaseVars] = useState<PromptVariable[]>([]);
  const [revBasePlaceholders, setRevBasePlaceholders] = useState<string[]>([]);
  const [restoreNotice, setRestoreNotice] = useState<RestoreNotice | null>(null);
  const revSysRef = useRef<HTMLTextAreaElement | null>(null);

  const restoreSeq = restoreNotice?.seq ?? 0;
  useEffect(() => {
    if (restoreSeq > 0) {
      revSysRef.current?.focus();
    }
  }, [restoreSeq]);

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
            const h = hydrateDraftForRef.current;
            if (h && h.promptId === selectedId && selectedIdRef.current === selectedId && draftGenRef.current === h.gen) {
              hydrateDraftForRef.current = null;
              const latest = r.data.revisions[0];
              if (latest) {
                setRevSys(latest.system_template);
                setRevUsr(latest.user_template);
                setRevModel(latest.default_model ?? '');
                setRevMaxTokens(latest.default_max_tokens != null ? String(latest.default_max_tokens) : '');
                setRevBaseVars(latest.variables);
                setRevBasePlaceholders(placeholdersOf(latest));
              }
            }
            return r;
          })
        : Promise.resolve({ data: null, requestId: '' }),
  );

  const builtRev = buildRevisionBody({
    system_template: revSys,
    user_template: revUsr,
    default_model: revModel,
    default_max_tokens: revMaxTokens,
    base_variables: revBaseVars,
    base_placeholders: revBasePlaceholders,
  });

  const markDraftEdited = () => {
    draftGenRef.current += 1;
    hydrateDraftForRef.current = null;
  };

  const runRender = async (pid: string, target: RenderTarget) => {
    if (renderAbortRef.current || target.invalid) return;
    const ctrl = new AbortController();
    renderAbortRef.current = ctrl;
    const seq = ++renderSeqRef.current;
    setRenderState({ status: 'pending' });
    try {
      const r = await request<PromptRenderResult>(`/admin/prompts/${encodeURIComponent(pid)}/render`, {
        method: 'POST',
        signal: ctrl.signal,
        body: buildRenderBody(target, renderVars),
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
    draftGenRef.current += 1;
    publishSeqRef.current += 1;
    hydrateDraftForRef.current = nextId ? { promptId: nextId, gen: draftGenRef.current } : null;
    setSelectedId(nextId);
    setRevBaseVars([]);
    setRevBasePlaceholders([]);
    setRendered(null);
    setRenderVer('');
    setRenderVars({});
    setRenderState({ status: 'idle' });
    setReviseState({ status: 'idle' });
    setRestoreNotice(null);
  };

  const publishRev = async (pid: string, body: Record<string, unknown>) => {
    if (reviseState.status === 'pending') return;
    const submitGen = draftGenRef.current;
    const seq = ++publishSeqRef.current;
    setReviseState({ status: 'pending' });
    try {
      const r = await request<PromptDetail>(`/admin/prompts/${encodeURIComponent(pid)}`, { method: 'PUT', body });
      reloadList();
      if (selectedIdRef.current !== pid) return;
      if (publishSeqRef.current === seq) {
        if (draftGenRef.current === submitGen) {
          hydrateDraftForRef.current = { promptId: pid, gen: submitGen };
          setRestoreNotice(null);
        }
        setReviseState({ status: 'ok', data: r.data, requestId: r.requestId });
      }
      reloadDetail();
    } catch (err) {
      if (selectedIdRef.current !== pid || publishSeqRef.current !== seq) return;
      setReviseState({ status: 'error', error: asApiError(err) });
    }
  };

  const loadRevisionIntoEditor = (rev: PromptRevision, nextVersion: number) => {
    draftGenRef.current += 1;
    publishSeqRef.current += 1;
    hydrateDraftForRef.current = null;
    setRevSys(rev.system_template);
    setRevUsr(rev.user_template);
    setRevModel(rev.default_model ?? '');
    setRevMaxTokens(rev.default_max_tokens != null ? String(rev.default_max_tokens) : '');
    setRevBaseVars(rev.variables);
    setRevBasePlaceholders(placeholdersOf(rev));
    setReviseState({ status: 'idle' });
    setRestoreNotice((prev) => ({
      version: rev.version,
      nextVersion,
      count: prev && prev.version === rev.version ? prev.count + 1 : 1,
      seq: (prev?.seq ?? 0) + 1,
    }));
  };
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
              const renderTarget = resolveRenderTarget(detail.revisions, renderVer);
              const activeVars = renderTarget.revision?.variables ?? [];
              return (
                <>
                  <form
                    class="form"
                    onSubmit={(e) => {
                      e.preventDefault();
                      if (builtRev.ok) void publishRev(selectedId, builtRev.body);
                    }}
                  >
                    <p class="small">
                      Current version: <strong>v{detail.current_version}</strong>. Publishing creates immutable{' '}
                      <strong>v{detail.current_version + 1}</strong>.
                    </p>
                    <p class={restoreNotice ? 'small' : 'visually-hidden'} role="status" aria-live="polite" aria-atomic="true">
                      {restoreNotice ? formatRestoreNotice(restoreNotice) : ''}
                    </p>
                    <label class="field">
                      <span>System template</span>
                      <textarea
                        ref={revSysRef}
                        rows={3}
                        value={revSys}
                        onInput={(e) => {
                          markDraftEdited();
                          setRevSys(e.currentTarget.value);
                        }}
                      />
                    </label>
                    <label class="field">
                      <span>User template</span>
                      <textarea
                        rows={3}
                        value={revUsr}
                        onInput={(e) => {
                          markDraftEdited();
                          setRevUsr(e.currentTarget.value);
                        }}
                      />
                    </label>
                    <div class="form-grid">
                      <label class="field">
                        <span>Default model</span>
                        <input
                          value={revModel}
                          onInput={(e) => {
                            markDraftEdited();
                            setRevModel(e.currentTarget.value);
                          }}
                        />
                      </label>
                      <label class="field">
                        <span>Default max tokens</span>
                        <input
                          value={revMaxTokens}
                          onInput={(e) => {
                            markDraftEdited();
                            setRevMaxTokens(e.currentTarget.value);
                          }}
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
                      void runRender(selectedId, renderTarget);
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
                            {v.name}{' '}
                            {v.default !== undefined && v.default !== null
                              ? `(default: ${v.default})`
                              : v.required
                                ? '(required)'
                                : '(optional)'}
                          </span>
                          <input
                            value={Object.hasOwn(renderVars, v.name) ? (renderVars[v.name] ?? '') : ''}
                            onInput={(e) => {
                              const nextVal = e.currentTarget.value;
                              setRenderVars((prev) =>
                                Object.fromEntries([...Object.entries(prev), [v.name, nextVal]]),
                              );
                            }}
                          />
                        </label>
                      ))}
                    </div>
                    {renderTarget.invalid && <p class="small">Version must be a positive integer.</p>}
                    <ActionStatus state={renderState} pending="Rendering" />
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

                  <PromptRevisionHistory
                    promptId={detail.id}
                    currentVersion={detail.current_version}
                    revisions={detail.revisions}
                    onLoadRevision={(rev) => loadRevisionIntoEditor(rev, detail.current_version + 1)}
                  />
                </>
              );
            }}
          </Show>
        </Section>
      )}

      <CreatePromptForm
        apps={apps}
        onCreated={(createdId) => {
          reloadList();
          selectPrompt(createdId);
        }}
      />
    </Page>
  );
}
