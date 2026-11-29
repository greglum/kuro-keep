/**
 * Persistent multi-turn conversation threads for apps with `store_threads` enabled.
 * Supports creating threads, streaming serialized turns with mandatory storage redaction,
 * branching from any prior assistant turn, and deleting threads.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { idleStream, streamThreadTurn, type StreamState } from '../lib/stream.ts';
import type { AppResource, ThreadDetail, ThreadMessage, ThreadSummary } from '../lib/types.ts';
import { InlineConfirm, SubmitButton, submitOnModEnter, Time } from '../components/Controls.tsx';
import { ActionStatus, Empty, Loading, Show } from '../components/State.tsx';
import { MaxTokens, modelChoices, ModelSelect } from './GeneratePanel.tsx';
import { StreamView } from './StreamView.tsx';

function branchMessages(messages: ThreadMessage[], leafId: string | null): ThreadMessage[] {
  if (messages.length === 0) return [];
  const byId = new Map(messages.map((m) => [m.id, m]));
  let cur: ThreadMessage | undefined = leafId ? byId.get(leafId) : messages.at(-1);
  const chain: ThreadMessage[] = [];
  const seen = new Set<string>();
  while (cur && !seen.has(cur.id)) {
    seen.add(cur.id);
    chain.push(cur);
    cur = cur.parent_id ? byId.get(cur.parent_id) : undefined;
  }
  return chain.toReversed();
}

export function ThreadsPanel({ resources }: { resources: AppResource[] }) {
  const models = modelChoices(resources);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const selectedIdRef = useRef<string | null>(null);
  const selectionGenRef = useRef(0);
  const [title, setTitle] = useState('');
  const [systemPrompt, setSystemPrompt] = useState('');
  const [model, setModel] = useState(models[0]?.id ?? '');
  const [maxTokens, setMaxTokens] = useState('512');
  const [draftsByThread, setDraftsByThread] = useState<Record<string, string>>({});
  const draftsRef = useRef<Record<string, string>>({});
  const [branchParentId, setBranchParentId] = useState<string | null>(null);
  const [stream, setStream] = useState<StreamState>(idleStream);
  const [streamNotice, setStreamNotice] = useState('');
  const ctrlRef = useRef<AbortController | null>(null);

  useEffect(() => () => ctrlRef.current?.abort(), []);

  const [threadsLoad, reloadThreads] = useLoad('workbench-threads', (signal) =>
    request<{ items: ThreadSummary[]; next_cursor: string | null }>('/threads', { signal, query: { limit: 50 } }),
  );

  const [detailLoad, reloadDetail] = useLoad<ThreadDetail | null>(
    selectedId === null ? 'thread-detail:empty' : `thread-detail:id:${selectedId}`,
    (signal) =>
      selectedId
        ? request<ThreadDetail>(`/threads/${encodeURIComponent(selectedId)}`, { signal })
        : Promise.resolve({ data: null, requestId: '' }),
  );

  const setDraftFor = (tid: string, next: string) => {
    draftsRef.current = { ...draftsRef.current, [tid]: next };
    setDraftsByThread(draftsRef.current);
  };

  const selectThread = (nextId: string | null) => {
    selectionGenRef.current += 1;
    ctrlRef.current?.abort();
    ctrlRef.current = null;
    selectedIdRef.current = nextId;
    setSelectedId(nextId);
    setBranchParentId(null);
    setStream(idleStream);
    setStreamNotice('');
  };

  const [createState, createThread, resetCreate] = useAction(
    (body: { title: string; system_prompt?: string; default_model?: string }) => {
      const gen = selectionGenRef.current;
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
    (id: string) =>
      request(`/threads/${encodeURIComponent(id)}`, { method: 'DELETE' }).then((r) => {
        const nextDrafts = { ...draftsRef.current };
        delete nextDrafts[id];
        draftsRef.current = nextDrafts;
        setDraftsByThread(nextDrafts);
        if (selectedIdRef.current === id) selectThread(null);
        return r;
      }),
    reloadThreads,
  );

  if (models.length === 0) {
    return (
      <Empty>
        <p>No language model is granted to you through this app.</p>
      </Empty>
    );
  }

  const activeModel = models.some((m) => m.id === model) ? model : (models[0]?.id ?? '');
  const currentDraft = selectedId ? (draftsByThread[selectedId] ?? '') : '';
  const busy = stream.phase === 'streaming';

  const sendTurn = async () => {
    const tid = selectedIdRef.current;
    const submittedRaw = tid ? (draftsRef.current[tid] ?? '') : '';
    const text = submittedRaw.trim();
    if (!tid || !text || busy) return;
    ctrlRef.current?.abort();
    const ctrl = new AbortController();
    ctrlRef.current = ctrl;
    setStreamNotice('');
    const tokens = Math.min(4096, Math.max(16, Number(maxTokens) || 512));
    const finalState = await streamThreadTurn(
      tid,
      {
        resource: activeModel,
        content: text,
        max_tokens: tokens,
        ...(branchParentId ? { parent_id: branchParentId } : {}),
      },
      ctrl.signal,
      (next) => {
        if (ctrlRef.current === ctrl && selectedIdRef.current === tid) setStream(next);
      },
    );
    const stillCurrent = ctrlRef.current === ctrl;
    if (stillCurrent) ctrlRef.current = null;
    if (!stillCurrent || selectedIdRef.current !== tid) return;
    if (finalState.phase === 'done') {
      reloadThreads();
      if (finalState.persisted === false) {
        setStream(finalState);
        setStreamNotice(
          'This reply completed and settled, but it was not saved to the thread (thread storage may have been disabled or the thread deleted).',
        );
      } else {
        if ((draftsRef.current[tid] ?? '') === submittedRaw) setDraftFor(tid, '');
        setBranchParentId(null);
        setStream(idleStream);
        reloadDetail();
      }
    } else if (finalState.phase === 'cancelled') {
      setStreamNotice(
        'Stopped viewing the live stream. If generation already started, it finishes and saves in the background. Refresh the thread to see it.',
      );
    }
  };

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
              ...(activeModel ? { default_model: activeModel } : {}),
            });
          }}
          onChange={() => {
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
            <ModelSelect models={models} value={activeModel} onChange={setModel} />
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

      <ActionStatus state={deleteState} pending="Deleting thread" />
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
                    onClick={() => {
                      if (t.default_model && models.some((m) => m.id === t.default_model)) setModel(t.default_model);
                      selectThread(selectedId === t.id ? null : t.id);
                    }}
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
                    onConfirm={() => void deleteThread(t.id)}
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
        <div class="card-form stack">
          <Show load={detailLoad} label="Loading thread" retry={reloadDetail}>
            {(detail) => {
              if (!detail || detail.id !== selectedId) return <Loading label="Loading thread" />;
              const visible = branchMessages(detail.messages, branchParentId);
              return (
                <div class="stack">
                  <div class="section-head">
                    <h3>{detail.title}</h3>
                    <span class="actions">
                      <button
                        type="button"
                        class="button button-small"
                        onClick={() => {
                          reloadThreads();
                          reloadDetail();
                        }}
                      >
                        Refresh thread
                      </button>
                      {branchParentId && (
                        <button
                          type="button"
                          class="button button-small"
                          onClick={() => setBranchParentId(null)}
                        >
                          Return to latest branch
                        </button>
                      )}
                    </span>
                  </div>
                  {detail.system_prompt && (
                    <p class="small">
                      System instruction: <code>{detail.system_prompt}</code>
                    </p>
                  )}
                  {visible.length === 0 ? (
                    <p class="dim">No messages yet. Send the first message below.</p>
                  ) : (
                    <ol class="thread-transcript">
                      {visible.map((m, idx) => (
                        <li key={m.id} class={`thread-msg thread-msg-${m.role}`}>
                          <div class="thread-msg-head">
                            <strong>{m.role === 'user' ? 'You' : (m.resource_id ?? 'Assistant')}</strong>
                            <span class="small dim">
                              <Time value={m.created_at} />
                              {m.output_tokens != null ? ` · ${m.output_tokens} out tokens` : ''}
                            </span>
                            {m.role === 'assistant' && (
                              <button
                                type="button"
                                class="button button-small thread-branch-btn"
                                aria-pressed={branchParentId === m.id}
                                onClick={() => setBranchParentId(branchParentId === m.id ? null : m.id)}
                              >
                                {branchParentId === m.id ? 'Branching here' : 'Branch from here'}
                                <span class="visually-hidden"> (message {idx + 1})</span>
                              </button>
                            )}
                          </div>
                          <div class="thread-msg-body">{m.content}</div>
                        </li>
                      ))}
                    </ol>
                  )}

                  <form
                    class="form"
                    onSubmit={(e) => {
                      e.preventDefault();
                      void sendTurn();
                    }}
                  >
                    <label class="field">
                      <span>{branchParentId ? 'Next message on selected branch' : 'Message'}</span>
                      <textarea
                        rows={4}
                        required
                        maxLength={20000}
                        value={currentDraft}
                        onInput={(e) => setDraftFor(selectedId, e.currentTarget.value)}
                        onKeyDown={submitOnModEnter}
                        aria-describedby="thread-msg-keys"
                      />
                      <small id="thread-msg-keys">Ctrl+Enter or Command+Enter sends the turn.</small>
                    </label>
                    <div class="form-row">
                      <ModelSelect models={models} value={activeModel} onChange={setModel} />
                      <MaxTokens value={maxTokens} onInput={setMaxTokens} />
                    </div>
                    <div class="form-actions">
                      <SubmitButton busy={busy} disabled={!currentDraft.trim()}>
                        {busy ? 'Generating...' : 'Send turn'}
                      </SubmitButton>
                      {busy && (
                        <button type="button" class="button" onClick={() => ctrlRef.current?.abort()}>
                          Stop viewing
                        </button>
                      )}
                    </div>
                  </form>
                  {streamNotice && (
                    <div class="notice notice-warn" role="status">
                      <p>{streamNotice}</p>
                    </div>
                  )}
                  {stream.phase !== 'idle' && <StreamView s={stream} label="Current reply" />}
                </div>
              );
            }}
          </Show>
        </div>
      )}
    </div>
  );
}
