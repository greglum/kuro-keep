/**
 * Persistent multi-turn conversation threads for apps with `store_threads` enabled.
 * Manages thread creation, list selection, deletion focus handoff, and per-thread draft storage,
 * delegating active thread viewing and turn streaming to `<ThreadView />`.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { nextCursor, request } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { AppResource, ThreadDetail, ThreadSummary } from '../lib/types.ts';
import { InlineConfirm, SubmitButton, Time } from '../components/Controls.tsx';
import { useCursorPager } from '../components/CursorPager.tsx';
import { ActionStatus, Empty, Show, useFieldFeedback } from '../components/State.tsx';
import { modelChoices, ModelSelect } from './GeneratePanel.tsx';
import { ThreadView } from './ThreadView.tsx';

export function ThreadsPanel({ resources }: { resources: AppResource[] }) {
  const models = modelChoices(resources);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const selectedIdRef = useRef<string | null>(null);
  const selectionGenRef = useRef(0);
  const [title, setTitle] = useState('');
  const [systemPrompt, setSystemPrompt] = useState('');
  const [newModel, setNewModel] = useState(models[0]?.id ?? '');
  const [draftsByThread, setDraftsByThread] = useState<Record<string, string>>({});
  const draftsRef = useRef<Record<string, string>>({});
  const [deletedNotice, setDeletedNotice] = useState<{ id: number; text: string; focus: boolean } | null>(null);
  const deleteNoticeSeqRef = useRef(0);
  const noticeRef = useRef<HTMLParagraphElement>(null);
  const detailWrapRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (deletedNotice?.focus) noticeRef.current?.focus();
  }, [deletedNotice]);

  const { cursor, firstPage, resetPaging, pager } = useCursorPager();
  const [threadsLoad, reloadThreads] = useLoad(`workbench-threads:${cursor ?? ''}`, (signal) =>
    request<{ items: ThreadSummary[]; next_cursor: string | null }>('/threads', {
      signal,
      query: { limit: 50, cursor },
    }),
  );

  const setDraftFor = (tid: string, next: string) => {
    draftsRef.current = { ...draftsRef.current, [tid]: next };
    setDraftsByThread(draftsRef.current);
  };

  const selectThread = (nextId: string | null) => {
    selectionGenRef.current += 1;
    selectedIdRef.current = nextId;
    setSelectedId(nextId);
    setDeletedNotice(null);
  };

  const [createState, createThread, resetCreate] = useAction(
    (body: { title: string; system_prompt?: string; default_model?: string }) => {
      const gen = selectionGenRef.current;
      setDeletedNotice(null);
      return request<ThreadDetail>('/threads', { method: 'POST', body }).then((r) => {
        setTitle('');
        setSystemPrompt('');
        resetPaging();
        if (selectionGenRef.current === gen) selectThread(r.data.id);
        return r;
      });
    },
    reloadThreads,
  );

  const fields = useFieldFeedback(createState);
  const [deleteState, deleteThread] = useAction(
    (t: ThreadSummary) => {
      setDeletedNotice(null);
      return request(`/threads/${encodeURIComponent(t.id)}`, { method: 'DELETE' }).then((r) => {
        const nextDrafts = { ...draftsRef.current };
        delete nextDrafts[t.id];
        draftsRef.current = nextDrafts;
        setDraftsByThread(nextDrafts);
        const active = document.activeElement;
        const deletedSelected = selectedIdRef.current === t.id;
        const focusInDeletedRow =
          active instanceof Element && active.closest('li[data-thread-id]')?.getAttribute('data-thread-id') === t.id;
        const focusInDeletedDetail =
          deletedSelected && active instanceof Node && (detailWrapRef.current?.contains(active) ?? false);
        const focusLostToBody = !active || active === document.body;
        const focus = focusInDeletedRow || focusInDeletedDetail || focusLostToBody;
        if (deletedSelected) selectThread(null);
        setDeletedNotice({
          id: ++deleteNoticeSeqRef.current,
          text: `Deleted thread "${t.title}".`,
          focus,
        });
        return r;
      });
    },
    reloadThreads,
  );

  if (models.length === 0) {
    return (
      <Empty>
        <p>No language model is granted to you through this app.</p>
      </Empty>
    );
  }

  const activeNewModel = models.some((m) => m.id === newModel) ? newModel : (models[0]?.id ?? '');

  return (
    <div class="stack">
      <div>
        <h2 id="threads-heading" tabIndex={-1}>Conversation threads</h2>
        <p class="small">
          Stored threads automatically redact built-in PII and secrets before saving and expire with app retention.
        </p>
      </div>

      <details class="disclosure">
        <summary>New thread</summary>
        <form
          class="form"
          onSubmit={(e) => {
            e.preventDefault();
            const cleanTitle = title.trim();
            if (!cleanTitle) return;
            void createThread({
              title: cleanTitle,
              ...(systemPrompt.trim() ? { system_prompt: systemPrompt.trim() } : {}),
              ...(activeNewModel ? { default_model: activeNewModel } : {}),
            });
          }}
          onInput={() => {
            if (createState.status !== 'pending') resetCreate();
          }}
        >
          <div class="form-grid-2">
            <label class="field">
              <span>Thread title</span>
              <input
                {...fields.props('title')}
                type="text"
                maxLength={200}
                required
                placeholder="Quarterly findings follow-up"
                value={title}
                onInput={(e) => setTitle(e.currentTarget.value)}
              />
              {fields.error('title')}
            </label>
            <ModelSelect models={models} value={activeNewModel} onChange={setNewModel} />
          </div>
          <label class="field">
            <span>System instruction (optional)</span>
            <textarea
              {...fields.props('system_prompt')}
              rows={2}
              maxLength={16000}
              value={systemPrompt}
              onInput={(e) => setSystemPrompt(e.currentTarget.value)}
              placeholder="Optional instruction saved for every turn in this thread"
            />
            {fields.error('system_prompt')}
          </label>
          <div class="form-actions">
            <SubmitButton busy={createState.status === 'pending'} disabled={!title.trim()}>
              Create thread
            </SubmitButton>
          </div>
          <ActionStatus state={createState} inline={['title', 'system_prompt']} pending="Creating thread" />
        </form>
      </details>

      <div>
        <ActionStatus state={deleteState} pending="Deleting thread" />
        <div aria-live="polite">
          {deletedNotice && (
            <p key={deletedNotice.id} ref={noticeRef} class="notice notice-ok" tabIndex={-1}>
              {deletedNotice.text}
            </p>
          )}
        </div>
      </div>
      <Show load={threadsLoad} label="Loading threads" retry={reloadThreads} retryFocus="threads-heading">
        {(page) => (
          <>
            {page.items.length === 0 ? (
              <Empty>
                <p>
                  {firstPage
                    ? 'No conversation threads yet. Open New thread above to start one.'
                    : 'No older threads.'}
                </p>
              </Empty>
            ) : (
              <ul class="rows rows-panel">
                {page.items.map((t) => (
                  <li key={t.id} data-thread-id={t.id}>
                    <button
                      type="button"
                      class="row-main thread-row-btn"
                      aria-pressed={selectedId === t.id}
                      onClick={() => selectThread(selectedId === t.id ? null : t.id)}
                    >
                      <span class="row-title">{t.title}</span>
                      <span class="row-sub">
                        {t.message_count} {t.message_count === 1 ? 'message' : 'messages'} · updated <Time value={t.updated_at} />
                      </span>
                    </button>
                    <InlineConfirm
                      label={
                        <>
                          Delete<span class="visually-hidden"> thread {t.title}</span>
                        </>
                      }
                      confirm="Delete thread"
                      busy={deleteState.status === 'pending'}
                      onConfirm={() => void deleteThread(t)}
                    >
                      Permanently deletes this thread and its messages.
                    </InlineConfirm>
                  </li>
                ))}
              </ul>
            )}
            {pager(nextCursor(page))}
          </>
        )}
      </Show>

      {selectedId && (
        <div ref={detailWrapRef}>
          <ThreadView
            threadId={selectedId}
            models={models}
            draft={draftsByThread[selectedId] ?? ''}
            draftsRef={draftsRef}
            selectedIdRef={selectedIdRef}
            selectionGenRef={selectionGenRef}
            onDraftChange={setDraftFor}
            onReloadThreads={reloadThreads}
          />
        </div>
      )}
    </div>
  );
}
