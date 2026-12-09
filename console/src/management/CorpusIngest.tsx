/**
 * Runtime document listing, ingestion, and deletion for pgvector resources.
 * Listing uses the read pool; ingestion and deletion require `writer_database_url` on the resource.
 */
import { useRef, useState } from 'preact/hooks';
import { ApiError, idempotencyKey, nextCursor, request, requestAll } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { App, Corpus, CorpusDocument, Resource } from '../lib/types.ts';
import { ActionStatus, Announce, Show, useFieldFeedback } from '../components/State.tsx';
import { FormActions, InlineConfirm } from '../components/Controls.tsx';
import { useCursorPager } from '../components/CursorPager.tsx';
import { DataTable } from '../components/Table.tsx';
import {
  ingestSuccessMessage,
  keyForSubmit,
  shouldClearKeyOnError,
  type IngestOutcome,
  type PendingIngestKey,
} from './corpusIngest.ts';

interface IngestResult extends IngestOutcome {
  corpus: string;
  document_id: string;
  chunks: number;
  visibility: string;
}

export function CorpusIngest({
  resourceId,
  corpora,
  hasWriter,
  onChanged,
}: {
  resourceId: string;
  corpora: Corpus[];
  hasWriter: boolean;
  onChanged: () => void;
}) {
  const [selectedCorpus, setSelectedCorpus] = useState(corpora[0]?.id ?? '');
  const activeCorpus = corpora.some((c) => c.id === selectedCorpus) ? selectedCorpus : (corpora[0]?.id ?? '');
  const [showIngest, setShowIngest] = useState(false);
  const [notice, setNotice] = useState('');

  // Documents sort by id, so the pager reads Previous and Next. A new corpus starts on page one.
  const { cursor, firstPage, pager } = useCursorPager({
    scope: JSON.stringify([resourceId, activeCorpus]),
    back: 'Previous',
    forward: 'Next',
  });
  const [docs, reloadDocs] = useLoad(
    `docs-${JSON.stringify([resourceId, activeCorpus, cursor ?? ''])}`,
    (signal) =>
      activeCorpus
        ? request<{ items: CorpusDocument[]; next_cursor: string | null }>(
            `/admin/resources/${encodeURIComponent(resourceId)}/documents`,
            { query: { corpus: activeCorpus, limit: 50, cursor }, signal },
          )
        : Promise.resolve({ data: { items: [], next_cursor: null }, requestId: '' }),
  );

  const [delState, runDelete] = useAction(
    (doc: CorpusDocument) =>
      request<{ corpus: string; document_id: string; grants_removed: number }>(
        `/admin/resources/${encodeURIComponent(resourceId)}/documents/${encodeURIComponent(doc.corpus)}/${encodeURIComponent(doc.id)}`,
        { method: 'DELETE' },
      ),
    (res) => {
      setNotice(`Deleted ${res.document_id} from ${res.corpus}.`);
      reloadDocs();
      onChanged();
    },
  );

  return (
    <div class="stack">
      {corpora.length > 0 && (
        <div class="stack">
          <label class="field">
            <span>Documents in corpus</span>
            <select value={activeCorpus} onChange={(e) => setSelectedCorpus(e.currentTarget.value)}>
              {corpora.map((c) => (
                <option key={c.id} value={c.id}>
                  {c.title ? `${c.title} (${c.id})` : c.id}
                </option>
              ))}
            </select>
          </label>
          <Show load={docs} label="Loading documents" retry={reloadDocs}>
            {(page) => (
              <>
                {page.items.length === 0 ? (
                  <p class="dim">
                    {firstPage ? `No documents in ${activeCorpus}.` : `No more documents in ${activeCorpus}.`}
                  </p>
                ) : (
                  <DataTable
                    label={`Documents in ${activeCorpus}`}
                    rows={page.items}
                    rowKey={(d) => d.id}
                    columns={[
                      {
                        label: 'Document',
                        head: true,
                        wrap: true,
                        cell: (d) => (
                          <>
                            {d.title} <code class="dim">{d.id}</code>
                          </>
                        ),
                      },
                      {
                        label: 'Source',
                        wrap: true,
                        cell: (d) => <code>{d.source_ref}</code>,
                      },
                      { label: 'Visibility', cell: (d) => d.visibility },
                      { label: 'Chunks', cell: (d) => String(d.chunks) },
                      ...(hasWriter
                        ? [
                            {
                              label: 'Actions',
                              actions: true,
                              hiddenLabel: true,
                              cell: (d: CorpusDocument) => (
                                <span class="actions">
                                  <InlineConfirm
                                    label={
                                      <>
                                        Delete<span class="visually-hidden"> {d.title}</span>
                                      </>
                                    }
                                    confirm="Delete"
                                    busy={delState.status === 'pending'}
                                    onConfirm={() => void runDelete(d)}
                                  >
                                    Removes chunks and document grants.
                                  </InlineConfirm>
                                </span>
                              ),
                            },
                          ]
                        : []),
                    ]}
                  />
                )}
                {pager(nextCursor(page))}
              </>
            )}
          </Show>
          <ActionStatus state={delState} pending="Deleting" />
        </div>
      )}

      {hasWriter ? (
        <div class="stack">
          <div>
            <button
              type="button"
              class="button button-small"
              aria-expanded={showIngest}
              onClick={() => {
                setNotice('');
                setShowIngest(!showIngest);
              }}
            >
              {showIngest ? 'Close ingest form' : 'Ingest document'}
            </button>
          </div>
          <Announce text={notice} />
          {showIngest && (
            <div class="card-form">
              <h4 class="card-form-title">Ingest document</h4>
              <IngestForm
                resourceId={resourceId}
                corpora={corpora}
                defaultCorpus={activeCorpus}
                onDone={(res) => {
                  setSelectedCorpus(res.corpus);
                  setShowIngest(false);
                  setNotice(ingestSuccessMessage(res, activeCorpus, res.document_id));
                  reloadDocs();
                  onChanged();
                }}
                onCancel={() => setShowIngest(false)}
              />
            </div>
          )}
        </div>
      ) : (
        <p class="small dim">
          Add a writer database connection on a new revision to ingest or delete documents from the console.
        </p>
      )}
    </div>
  );
}

function IngestForm({
  resourceId,
  corpora,
  defaultCorpus,
  onDone,
  onCancel,
}: {
  resourceId: string;
  corpora: Corpus[];
  defaultCorpus: string;
  onDone: (res: IngestResult) => void;
  onCancel: () => void;
}) {
  const [meta] = useLoad(`ingest-meta-${resourceId}`, async (signal) => {
    const [apps, resources] = await Promise.all([
      requestAll<App>('/admin/apps', { signal }),
      requestAll<Resource>('/admin/resources', { signal }),
    ]);
    return {
      data: {
        apps: apps.data.items.filter((a) => a.enabled),
        embedModels: resources.data.items.filter((r) => r.enabled && r.capabilities.includes('model.embed')),
      },
      requestId: apps.requestId,
    };
  });

  const [mode, setMode] = useState<'existing' | 'new'>(corpora.length > 0 ? 'existing' : 'new');
  const [corpusId, setCorpusId] = useState(defaultCorpus);
  const [content, setContent] = useState('');
  const [fileNote, setFileNote] = useState('');
  const [fileError, setFileError] = useState(false);
  const [problem, setProblem] = useState('');
  const pendingKeyRef = useRef<PendingIngestKey | null>(null);
  const fileLoadSeqRef = useRef(0);

  const [state, run] = useAction(
    async ({ body, key }: { body: Record<string, unknown>; key: string }) => {
      try {
        const res = await request<IngestResult>(`/admin/resources/${encodeURIComponent(resourceId)}/documents`, {
          method: 'POST',
          headers: { 'idempotency-key': key },
          body,
        });
        pendingKeyRef.current = null;
        return res;
      } catch (err) {
        if (err instanceof ApiError && shouldClearKeyOnError(err)) {
          pendingKeyRef.current = null;
        }
        throw err;
      }
    },
    onDone,
  );

  const fields = useFieldFeedback(state);
  const onFile = async (e: Event) => {
    const input = e.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    const seq = ++fileLoadSeqRef.current;
    if (file.size > 512 * 1024) {
      input.value = '';
      setFileError(true);
      setFileNote('File is larger than 512 KiB. Paste a shorter excerpt or split it.');
      return;
    }
    try {
      const text = await file.text();
      if (seq !== fileLoadSeqRef.current) return;
      setContent(text);
      setFileError(false);
      setFileNote(`Loaded ${file.name}.`);
    } catch {
      if (seq !== fileLoadSeqRef.current) return;
      input.value = '';
      setFileError(true);
      setFileNote('Could not read the selected file.');
    }
  };

  const submit = (form: HTMLFormElement) => {
    const f = new FormData(form);
    const appId = String(f.get('app_id') ?? '').trim();
    const corpus = (mode === 'existing' ? corpusId : String(f.get('new_corpus') ?? '')).trim();
    const documentId = String(f.get('document_id') ?? '').trim();
    const title = String(f.get('title') ?? '').trim();
    const sourceRef = String(f.get('source_ref') ?? '').trim();
    const visibility = String(f.get('visibility') ?? 'corpus');
    if (!appId) return setProblem('Choose an app to bill the embedding spend to.');
    if (!corpus) return setProblem('Enter or choose a corpus ID.');
    if (!content.trim()) return setProblem('Enter or load document text.');

    const body: Record<string, unknown> = {
      app_id: appId,
      corpus,
      document_id: documentId,
      title,
      source_ref: sourceRef,
      visibility,
      content,
    };
    if (mode === 'new') {
      body['corpus_title'] = String(f.get('corpus_title') ?? '').trim();
      body['embedding_resource'] = String(f.get('embedding_resource') ?? '').trim();
    }
    const chunkRaw = String(f.get('chunk_chars') ?? '').trim();
    const overlapRaw = String(f.get('overlap_chars') ?? '').trim();
    if (chunkRaw) body['chunk_chars'] = Number(chunkRaw);
    if (overlapRaw) body['overlap_chars'] = Number(overlapRaw);
    setProblem('');
    const next = keyForSubmit(pendingKeyRef.current, JSON.stringify(body), idempotencyKey);
    pendingKeyRef.current = next;
    void run({ body, key: next.key });
  };

  return (
    <Show load={meta} label="Loading apps and embedding models">
      {({ apps, embedModels }) => (
        <form
          class="form"
          onSubmit={(e) => {
            e.preventDefault();
            submit(e.currentTarget);
          }}
        >
          <div class="form-row">
            <label class="field">
              <span>Bill embedding spend to app</span>
              <select {...fields.props('app_id')} name="app_id" required>
                <option value="">Choose an app</option>
                {apps.map((a) => (
                  <option key={a.id} value={a.id}>
                    {a.display_name} ({a.id})
                  </option>
                ))}
              </select>
              {fields.error('app_id')}
            </label>
            <label class="field">
              <span>Visibility</span>
              <select {...fields.props('visibility')} name="visibility" defaultValue="corpus">
                <option value="corpus">Corpus (everyone with corpus grant)</option>
                <option value="restricted">Restricted (document grant required)</option>
              </select>
              {fields.error('visibility')}
            </label>
          </div>

          {corpora.length > 0 && (
            <fieldset class="field">
              <legend>Target corpus</legend>
              <label class="check">
                <input type="radio" name="corpus_mode" checked={mode === 'existing'} onChange={() => setMode('existing')} /> Existing
                corpus
              </label>
              <label class="check">
                <input type="radio" name="corpus_mode" checked={mode === 'new'} onChange={() => setMode('new')} /> New corpus
              </label>
            </fieldset>
          )}

          {mode === 'existing' ? (
            <label class="field">
              <span>Corpus</span>
              <select {...fields.props('corpus')} value={corpusId} onChange={(e) => setCorpusId(e.currentTarget.value)} required>
                {corpora.map((c) => (
                  <option key={c.id} value={c.id}>
                    {c.title ? `${c.title} (${c.id})` : c.id}
                  </option>
                ))}
              </select>
              {fields.error('corpus')}
            </label>
          ) : (
            <div class="form-row">
              <label class="field">
                <span>New corpus ID</span>
                <input {...fields.props('corpus')} name="new_corpus" required pattern="[A-Za-z0-9_\-]{1,64}" autocomplete="off" spellcheck={false} />
                {fields.error('corpus')}
              </label>
              <label class="field">
                <span>Corpus title</span>
                <input {...fields.props('corpus_title')} name="corpus_title" required autocomplete="off" />
                {fields.error('corpus_title')}
              </label>
              <label class="field">
                <span>Embedding model</span>
                <select {...fields.props('embedding_resource')} name="embedding_resource" required>
                  <option value="">Choose an embedding model</option>
                  {embedModels.map((m) => (
                    <option key={m.id} value={m.id}>
                      {m.display_name} ({m.id})
                    </option>
                  ))}
                </select>
                {fields.error('embedding_resource')}
              </label>
            </div>
          )}

          <div class="form-row">
            <label class="field">
              <span>Document ID</span>
              <input {...fields.props('document_id')} name="document_id" required autocomplete="off" spellcheck={false} placeholder="handbook-overview" />
              {fields.error('document_id')}
            </label>
            <label class="field">
              <span>Document title</span>
              <input {...fields.props('title')} name="title" required autocomplete="off" />
              {fields.error('title')}
            </label>
            <label class="field">
              <span>Source reference</span>
              <input {...fields.props('source_ref')} name="source_ref" required autocomplete="off" spellcheck={false} placeholder="docs/overview.md" />
              {fields.error('source_ref')}
            </label>
          </div>

          <label class="field">
            <span>Load from text or Markdown file (optional)</span>
            <input type="file" accept=".md,.txt,text/plain,text/markdown" onChange={(e) => void onFile(e)} />
            <small
              role="status"
              aria-live="polite"
              aria-atomic="true"
              class={fileNote ? (fileError ? 'field-error' : undefined) : 'visually-hidden'}
            >
              {fileNote}
            </small>
          </label>

          <label class="field">
            <span>Document text</span>
            <textarea
              {...fields.props('content')}
              name="content"
              rows={8}
              required
              value={content}
              onInput={(e) => setContent((e.currentTarget as HTMLTextAreaElement).value)}
            />
            {fields.error('content')}
          </label>

          <div class="form-row">
            <label class="field">
              <span>Chunk size (characters, optional)</span>
              <input {...fields.props('chunk_chars')} name="chunk_chars" type="number" min={100} max={8000} placeholder="1200" />
              {fields.error('chunk_chars')}
            </label>
            <label class="field">
              <span>Overlap (characters, optional)</span>
              <input {...fields.props('overlap_chars')} name="overlap_chars" type="number" min={0} max={7999} placeholder="150" />
              {fields.error('overlap_chars')}
            </label>
          </div>

          {problem && (
            <p class="field-error" role="alert">
              {problem}
            </p>
          )}
          <ActionStatus state={state} inline={[
              'app_id', 'visibility', 'corpus', 'document_id', 'title', 'source_ref', 'content', 'chunk_chars', 'overlap_chars',
              ...(mode === 'new' ? ['corpus_title', 'embedding_resource'] : []),
            ]} pending="Embedding and saving" />
          <FormActions busy={state.status === 'pending'} onCancel={onCancel}>Ingest document</FormActions>
        </form>
      )}
    </Show>
  );
}
