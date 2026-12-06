/**
 * Active conversation thread view: header, refresh, branching transcript, and serialized turn
 * composer with its own model selection synced from `detail.default_model`.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { count } from '../lib/format.ts';
import { useLoad } from '../lib/hooks.ts';
import { idleStream, streamThreadTurn, type StreamState } from '../lib/stream.ts';
import type { AppResource, ThreadDetail } from '../lib/types.ts';
import { SubmitButton, submitOnModEnter, Time } from '../components/Controls.tsx';
import { Loading, Show } from '../components/State.tsx';
import { MaxTokens, ModelSelect } from './GeneratePanel.tsx';
import { clampTokens, exceedsInputChars, modelLimits } from './modelLimits.ts';
import { StopButton, StreamView } from './StreamView.tsx';
import { resolveBranch, shouldShowThreadStream } from './threadTree.ts';

interface ThreadViewProps {
  threadId: string;
  models: AppResource[];
  draft: string;
  draftsRef: { current: Record<string, string> };
  selectedIdRef: { current: string | null };
  selectionGenRef: { current: number };
  onDraftChange: (threadId: string, next: string) => void;
  onReloadThreads: () => void;
}

export function ThreadView({
  threadId,
  models,
  draft,
  draftsRef,
  selectedIdRef,
  selectionGenRef,
  onDraftChange,
  onReloadThreads,
}: ThreadViewProps) {
  const [turnModelChoice, setTurnModelChoice] = useState<{ threadId: string; model: string } | null>(null);
  const [maxTokens, setMaxTokens] = useState('512');
  const [draftError, setDraftError] = useState('');
  const [branchParentId, setBranchParentId] = useState<string | null>(null);
  const [stream, setStream] = useState<StreamState>(idleStream);
  const [streamThreadId, setStreamThreadId] = useState<string>(threadId);
  const [streamNotice, setStreamNotice] = useState('');
  const ctrlRef = useRef<AbortController | null>(null);

  useEffect(
    () => () => {
      const ctrl = ctrlRef.current;
      ctrlRef.current = null;
      ctrl?.abort();
    },
    [],
  );

  useEffect(() => {
    const ctrl = ctrlRef.current;
    ctrlRef.current = null;
    ctrl?.abort();
    setTurnModelChoice(null);
    setBranchParentId(null);
    setStreamThreadId(threadId);
    setStream(idleStream);
    setStreamNotice('');
    setDraftError('');
  }, [threadId]);

  const [detailLoad, reloadDetail] = useLoad<ThreadDetail>(`thread-detail:id:${threadId}`, (signal) =>
    request<ThreadDetail>(`/threads/${encodeURIComponent(threadId)}`, { signal }),
  );

  const detail = detailLoad.status === 'ok' && detailLoad.data.id === threadId ? detailLoad.data : null;
  const resolved = detail ? resolveBranch(detail.messages, branchParentId) : { messages: [], parentId: null };
  const activeBranchParentId = resolved.parentId;
  const chosenModel =
    turnModelChoice && detail && turnModelChoice.threadId === detail.id
      ? turnModelChoice.model
      : (detail?.default_model ?? '');
  const activeModel = models.some((m) => m.id === chosenModel) ? chosenModel : (models[0]?.id ?? '');
  const limits = modelLimits(models.find((m) => m.id === activeModel));
  const { minTokens, maxTokens: tokenMax, maxInputChars } = limits;
  const busy = stream.phase === 'streaming';
  useEffect(() => {
    setMaxTokens((current) => {
      const next = String(clampTokens(current, { minTokens, maxTokens: tokenMax }));
      return next === current ? current : next;
    });
  }, [minTokens, tokenMax]);

  const sendTurn = async () => {
    const tid = selectedIdRef.current;
    const gen = selectionGenRef.current;
    const submittedRaw = tid ? (draftsRef.current[tid] ?? '') : '';
    const text = submittedRaw.trim();
    if (!tid || tid !== threadId || !text || busy || ctrlRef.current) return;
    if (exceedsInputChars([text], maxInputChars)) {
      setDraftError(`A message can be at most ${count(maxInputChars)} characters.`);
      return;
    }
    const ctrl = new AbortController();
    ctrlRef.current = ctrl;
    setStreamThreadId(tid);
    setStreamNotice('');
    setDraftError('');
    const tokens = clampTokens(maxTokens, limits);
    const finalState = await streamThreadTurn(
      tid,
      {
        resource: activeModel,
        content: text,
        max_tokens: tokens,
        ...(activeBranchParentId ? { parent_id: activeBranchParentId } : {}),
      },
      ctrl.signal,
      (next) => {
        if (ctrlRef.current === ctrl && selectedIdRef.current === tid && selectionGenRef.current === gen) {
          setStream(next);
        }
      },
    );
    const stillCurrent =
      ctrlRef.current === ctrl && selectedIdRef.current === tid && selectionGenRef.current === gen;
    if (ctrlRef.current === ctrl) ctrlRef.current = null;
    if (!stillCurrent) return;
    if (finalState.phase === 'done') {
      onReloadThreads();
      if (finalState.persisted === false) {
        setStream(finalState);
        setStreamNotice(
          'This reply completed and settled, but it was not saved to the thread ' +
            '(thread storage may have been disabled or the thread deleted).',
        );
      } else {
        if ((draftsRef.current[tid] ?? '') === submittedRaw) onDraftChange(tid, '');
        setBranchParentId(null);
        setStream(idleStream);
        reloadDetail();
      }
    } else if (finalState.phase === 'cancelled') {
      setStreamNotice(
        'Stopped viewing the live stream. If generation already started, it finishes and saves in the background. ' +
          'Refresh the thread to see it.',
      );
    }
  };

  return (
    <div class="card-form stack">
      <Show load={detailLoad} label="Loading thread" retry={reloadDetail}>
        {(loaded) => {
          if (loaded.id !== threadId) return <Loading label="Loading thread" />;
          const visible = resolved.messages;
          return (
            <div class="stack">
              <div class="section-head">
                <h3>{loaded.title}</h3>
                <span class="actions">
                  <button
                    type="button"
                    class="button button-small"
                    onClick={() => {
                      if (!busy && stream.phase === 'cancelled') {
                        setBranchParentId(null);
                        setStream(idleStream);
                        setStreamNotice('');
                      }
                      onReloadThreads();
                      reloadDetail();
                    }}
                  >
                    Refresh thread
                  </button>
                  {activeBranchParentId && (
                    <button type="button" class="button button-small" onClick={() => setBranchParentId(null)}>
                      Return to latest branch
                    </button>
                  )}
                </span>
              </div>
              {loaded.system_prompt && (
                <p class="small">
                  System instruction: <code>{loaded.system_prompt}</code>
                </p>
              )}
              {visible.length === 0 ? (
                <p class="dim">No messages yet. Send the first message below.</p>
              ) : (
                <ol class="thread-transcript">
                  {visible.map((m, idx) => (
                    <li key={m.id} class={`thread-msg thread-msg-${m.role}`}>
                      <div class="thread-msg-head">
                        <strong>
                          {m.role === 'user'
                            ? 'You'
                            : (models.find((model) => model.id === m.resource_id)?.display_name ?? m.resource_id ?? 'Assistant')}
                        </strong>
                        <span class="small dim">
                          <Time value={m.created_at} />
                          {m.output_tokens != null ? ` · ${m.output_tokens} out tokens` : ''}
                        </span>
                        {m.role === 'assistant' && (
                          <button
                            type="button"
                            class="button button-small thread-branch-btn"
                            aria-pressed={activeBranchParentId === m.id}
                            onClick={() => setBranchParentId(activeBranchParentId === m.id ? null : m.id)}
                          >
                            {activeBranchParentId === m.id ? 'Branching here' : 'Branch from here'}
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
                  <span>{activeBranchParentId ? 'Next message on selected branch' : 'Message'}</span>
                  <textarea
                    rows={4}
                    required
                    maxLength={maxInputChars}
                    value={draft}
                    onInput={(e) => {
                      if (draftError) setDraftError('');
                      onDraftChange(threadId, e.currentTarget.value);
                    }}
                    onKeyDown={submitOnModEnter}
                    aria-describedby="thread-msg-keys"
                  />
                  <small id="thread-msg-keys">Ctrl+Enter or Command+Enter sends the turn.</small>
                </label>
                {draftError && (
                  <p class="field-error" role="alert">
                    {draftError}
                  </p>
                )}
                <div class="form-row">
                  <ModelSelect
                    models={models}
                    value={activeModel}
                    onChange={(next) => setTurnModelChoice({ threadId: loaded.id, model: next })}
                  />
                  <MaxTokens value={maxTokens} onInput={setMaxTokens} min={minTokens} max={tokenMax} />
                </div>
                <div class="form-actions">
                  <SubmitButton busy={busy} disabled={!draft.trim()}>
                    {busy ? 'Generating…' : 'Send turn'}
                  </SubmitButton>
                  {busy && <StopButton onStop={() => ctrlRef.current?.abort()}>Stop viewing</StopButton>}
                </div>
              </form>
            </div>
          );
        }}
      </Show>
      {shouldShowThreadStream(streamThreadId, threadId, stream.phase, streamNotice) && (
        <>
          {streamNotice && (
            <div class="notice notice-warn" role="status">
              <p>{streamNotice}</p>
            </div>
          )}
          {stream.phase !== 'idle' && <StreamView s={stream} label="Current reply" />}
        </>
      )}
    </div>
  );
}
