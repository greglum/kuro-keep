/**
 * Persistent multi-turn conversation threads for apps with `store_threads` enabled.
 * Manages thread creation, list selection, deletion focus handoff, and per-thread draft storage,
 * delegating active thread viewing and turn streaming to `<ThreadView />`.
 */
import { useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { AppResource, ThreadDetail, ThreadSummary } from '../lib/types.ts';
import { InlineConfirm, SubmitButton, Time } from '../components/Controls.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';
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
  const [deletedNotice, setDeletedNotice] = useState('');

  const [threadsLoad, reloadThreads] = useLoad('workbench-threads', (signal) =>
    request<{ items: ThreadSummary[]; next_cursor: string | null }>('/threads', { signal, query: { limit: 50 } }),
  );

  const setDraftFor = (tid: string, next: string) => {
    draftsRef.current = { ...draftsRef.current, [tid]: next };
    setDraftsByThread(draftsRef.current);
  };

  const selectThread = (nextId: string | null) => {
    selectionGenRef.current += 1;
    selectedIdRef.current = nextId;
    setSelectedId(nextId);
    setDeletedNotice('');
  };

  const [createState, createThread, resetCreate] = useAction(
    (body: { title: string; system_prompt?: string; default_model?: string }) => {
      const gen = selectionGenRef.current;
      setDeletedNotice('');
      return request<ThreadDetail>('/threads', { method: 'POST', body }).then((r) => {
        setTitle('');
        setSystemPrompt('');
        if (selectionGenRef.current === gen) selectThread(r.data.id);
        return r;
      });
    },
    reloadThreads,
  );

  const [deleteState, deleteThread] = useAction(
    (t: ThreadSummary) => {
      setDeletedNotice('');
      return request(`/threads/${encodeURIComponent(t.id)}`, { method: 'DELETE' }).then((r) => {
        const nextDrafts = { ...draftsRef.current };
        delete nextDrafts[t.id];
        draftsRef.current = nextDrafts;
        setDraftsByThread(nextDrafts);
        if (selectedIdRef.current === t.id) selectThread(null);
        setDeletedNotice(`Deleted thread "${t.title}".`);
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
        <h2>Conversation threads</h2>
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
                type="text"
                maxLength={200}
                required
                placeholder="Quarterly findings follow-up"
                value={title}
                onInput={(e) => setTitle(e.currentTarget.value)}
              />
            </label>
            <ModelSelect models={models} value={activeNewModel} onChange={setNewModel} />
          </div>
          <label class="field">
            <span>System instruction (optional)</span>
            <textarea
              rows={2}
              maxLength={16000}
              value={systemPrompt}
              onInput={(e) => setSystemPrompt(e.currentTarget.value)}
              placeholder="Optional instruction saved for every turn in this thread"
            />
          </label>
          <div class="form-actions">
            <SubmitButton busy={createState.status === 'pending'} disabled={!title.trim()}>
              Create thread
            </SubmitButton>
          </div>
          <ActionStatus state={createState} pending="Creating thread" />
        </form>
      </details>

      <div>
        <ActionStatus state={deleteState} pending="Deleting thread" />
        <Announce text={deletedNotice} />
      </div>
      <Show load={threadsLoad} label="Loading threads" retry={reloadThreads}>
        {(page) =>
          page.items.length === 0 ? (
            <Empty>
              <p>No conversation threads yet. Open New thread above to start one.</p>
            </Empty>
          ) : (
            <ul class="rows rows-panel">
              {page.items.map((t) => (
                <li key={t.id}>
                  <button
                    type="button"
                    class="row-main thread-row-btn"
                    aria-pressed={selectedId === t.id}
                    onClick={() => selectThread(selectedId === t.id ? null : t.id)}
                  >
                    <span class="row-title">{t.title}</span>
                    <span class="row-sub">
                      {t.message_count} messages · updated <Time value={t.updated_at} />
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
          )
        }
      </Show>

      {selectedId && (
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
      )}
    </div>
  );
}
