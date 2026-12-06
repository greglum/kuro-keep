/**
 * Resources -> Prompts: versioned prompt templates, immutable revisions, and variable render preview.
 */
import type { JSX } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction, useLoad, useLoadAll, type ActionState } from '../lib/hooks.ts';
import { asApiError } from '../lib/loadState.ts';
import type {
  App,
  PromptDetail,
  PromptRevision,
  PromptSummary,
  PromptVariable,
} from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { InlineConfirm, SubmitButton, StatusBadge } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Loading, Show, useFieldFeedback } from '../components/State.tsx';
import { buildRevisionBody, extractAllPlaceholders } from './promptBody.ts';
import { CreatePromptForm } from './CreatePromptForm.tsx';
import { PromptRenderPreview } from './PromptRenderPreview.tsx';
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

  const [appsLoad] = useLoadAll<App>('prompt-apps', '/admin/apps');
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

  const selectPrompt = (nextId: string | null) => {
    selectedIdRef.current = nextId;
    draftGenRef.current += 1;
    publishSeqRef.current += 1;
    hydrateDraftForRef.current = nextId ? { promptId: nextId, gen: draftGenRef.current } : null;
    setSelectedId(nextId);
    setRevBaseVars([]);
    setRevBasePlaceholders([]);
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

  const fields = useFieldFeedback(reviseState);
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
              <>
                {page.items.length >= 200 && <p class="small dim">Showing the first 200 prompts (the endpoint limit).</p>}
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
                        <StatusBadge enabled={p.enabled} />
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
                            aria-disabled={toggleState.status === 'pending' || undefined}
                            onClick={() => {
                              if (toggleState.status === 'pending') return;
                              void togglePrompt({ pid: p.id, enabled: !p.enabled });
                            }}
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
              </>
            )
          }
        </Show>
      </Section>

      {selectedId && (
        <Section title={`Prompt ${selectedId}`}>
          <Show load={detailLoad} label="Loading prompt revisions" retry={reloadDetail}>
            {(detail) => {
              if (!detail || detail.id !== selectedId) {
                return <Loading label="Loading prompt revisions" />;
              }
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
                        {...fields.props('system_template')}
                        ref={revSysRef}
                        rows={3}
                        value={revSys}
                        onInput={(e) => {
                          markDraftEdited();
                          setRevSys(e.currentTarget.value);
                        }}
                      />
                      {fields.error('system_template')}
                    </label>
                    <label class="field">
                      <span>User template</span>
                      <textarea
                        {...fields.props('user_template')}
                        rows={3}
                        value={revUsr}
                        onInput={(e) => {
                          markDraftEdited();
                          setRevUsr(e.currentTarget.value);
                        }}
                      />
                      {fields.error('user_template')}
                    </label>
                    <div class="form-grid">
                      <label class="field">
                        <span>Default model</span>
                        <input
                          {...fields.props('default_model')}
                          value={revModel}
                          onInput={(e) => {
                            markDraftEdited();
                            setRevModel(e.currentTarget.value);
                          }}
                        />
                        {fields.error('default_model')}
                      </label>
                      <label class="field">
                        <span>Default max tokens</span>
                        <input
                          {...fields.props('default_max_tokens')}
                          value={revMaxTokens}
                          onInput={(e) => {
                            markDraftEdited();
                            setRevMaxTokens(e.currentTarget.value);
                          }}
                          inputMode="numeric"
                        />
                        {fields.error('default_max_tokens')}
                      </label>
                    </div>
                    {!builtRev.ok && <p class="small">{builtRev.error}</p>}
                    <ActionStatus state={reviseState} inline={['system_template', 'user_template', 'default_model', 'default_max_tokens']} pending="Publishing revision" />
                    <div class="form-actions">
                      <SubmitButton busy={reviseState.status === 'pending'} disabled={!builtRev.ok}>
                        Publish v{detail.current_version + 1}
                      </SubmitButton>
                    </div>
                  </form>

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
          <PromptRenderPreview
            key={selectedId}
            promptId={selectedId}
            revisions={
              detailLoad.status === 'ok' && detailLoad.data && detailLoad.data.id === selectedId
                ? detailLoad.data.revisions
                : null
            }
          />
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
