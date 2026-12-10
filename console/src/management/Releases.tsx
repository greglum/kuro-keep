/**
 * Releases for one app: upload, activate, roll back, preview and retire. Choosing a file starts
 * the upload (it never changes the live release); a validated upload offers Activate in place.
 * Activation sends the version the list was read at, so two operators cannot overwrite each other.
 */
import { useRef, useState } from 'preact/hooks';
import { ApiError, refreshCsrf } from '../lib/api.ts';
import { bytes } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { Release, StagedRelease } from '../lib/types.ts';
import { uploadRelease } from '../lib/upload.ts';
import { Section } from '../components/Page.tsx';
import { SubmitButton, Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Announce, Empty, ErrorNotice, RequestId, Show } from '../components/State.tsx';
import { Dialog } from '../components/Dialog.tsx';
import { PreviewLauncher } from './Preview.tsx';
import { ActivateButton } from './ActivateButton.tsx';
import { isLiveRelease, loadReleases, retire, stateLabel, type ReleaseList } from './releaseStatus.ts';

export function ReleasesPanel({ appId, canPreview, onLive }: { appId: string; canPreview: boolean; onLive: () => void }) {
  const [live, setLive] = useState('');
  const [preview, setPreview] = useState<{ release: string; n: number } | null>(null);
  const [list, reload] = useLoad(`releases-${appId}`, (signal) => loadReleases(appId, signal));
  const [retiring, setRetiring] = useState<Release | null>(null);
  const [retireState, runRetire, resetRetire] = useAction(
    (release: string) => retire(appId, release),
    () => {
      setRetiring(null);
      reload();
    },
    reload,
  );
  const changed = (rel: string) => {
    if (rel) setLive(`Release ${rel} is live.`);
    reload();
    onLive();
  };

  return (
    <>
      <Announce text={live} />
      <Show load={list} label="Loading releases" retry={reload} retryFocus="s-releases">
        {(data) => (
          <>
            <UploadRelease appId={appId} list={data} onUploaded={reload} onLive={changed} />
            <Section title="Releases" id="s-releases" panel={false}>
              {data.items.length === 0 ? (
                <Empty>
                  <p>No releases yet. Upload a built archive above.</p>
                </Empty>
              ) : (
                <ReleaseTable
                  data={data}
                  appId={appId}
                  canPreview={canPreview}
                  onLive={changed}
                  onPreview={(release) => setPreview((p) => ({ release, n: (p?.n ?? 0) + 1 }))}
                  onRetire={(r) => {
                    resetRetire();
                    setRetiring(r);
                  }}
                />
              )}
            </Section>
            {canPreview && <PreviewLauncher appId={appId} request={preview} />}
          </>
        )}
      </Show>
      <Dialog open={retiring != null} title="Retire release" onClose={() => setRetiring(null)}>
        {retiring && (
          <form
            class="form"
            onSubmit={(e) => {
              e.preventDefault();
              void runRetire(retiring.release ?? '');
            }}
          >
            <p>
              Retire <code>{retiring.release}</code>? Its pinned files stop loading, and it can never be activated again.
            </p>
            <ActionStatus state={retireState} pending="Retiring" />
            <div class="form-actions">
              <SubmitButton busy={retireState.status === 'pending'} class="button button-danger">
                Retire release
              </SubmitButton>
              <button type="button" class="button" data-autofocus onClick={() => setRetiring(null)}>
                Cancel
              </button>
            </div>
          </form>
        )}
      </Dialog>
    </>
  );
}

function ReleaseTable({
  data,
  appId,
  canPreview,
  onLive,
  onPreview,
  onRetire,
}: {
  data: ReleaseList;
  appId: string;
  canPreview: boolean;
  onLive: (release: string) => void;
  onPreview: (release: string) => void;
  onRetire: (r: Release) => void;
}) {
  return (
    <DataTable
      label="Releases table"
      rows={data.items}
      rowKey={(r) => r.upload_id}
      columns={[
        {
          label: 'Release',
          head: true,
          cell: (r) => (r.release ? <code>{r.release}</code> : <span class="dim">Unnamed upload</span>),
        },
        {
          label: 'State',
          cell: (r) => {
            const live = isLiveRelease(r, data.active_release);
            return (
              <>
                <span class={`badge badge-${live ? 'ok' : r.state === 'rejected' ? 'bad' : 'off'}`}>
                  {live ? 'Live' : stateLabel[r.state]}
                </span>
                {r.reason && <p class="small cell-wrap">{r.reason}</p>}
              </>
            );
          },
        },
        { label: 'Uploaded', cell: (r) => <Time value={r.created_at} /> },
        {
          label: 'Size',
          cell: (r) =>
            r.unpacked_bytes != null ? (
              <>
                {bytes(r.unpacked_bytes)}
                {r.file_count != null && <span class="dim"> · {r.file_count} files</span>}
              </>
            ) : (
              <span class="dim">Not unpacked</span>
            ),
        },
        {
          label: 'Actions',
          actions: true,
          hiddenLabel: true,
          cell: (r) => {
            const live = isLiveRelease(r, data.active_release);
            const usable = r.state === 'validated' || live;
            if (!r.release || !usable) return null;
            return (
              <span class="actions">
                {!live && <ActivateButton appId={appId} list={data} release={r} onDone={onLive} />}
                {canPreview && (
                  <button type="button" class="button button-small" onClick={() => onPreview(r.release ?? '')}>
                    Preview<span class="visually-hidden"> {r.release}</span>
                  </button>
                )}
                {!live && (
                  <button type="button" class="button button-small button-quiet" onClick={() => onRetire(r)}>
                    Retire<span class="visually-hidden"> {r.release}</span>
                  </button>
                )}
              </span>
            );
          },
        },
      ]}
    />
  );
}

type Upload =
  | { status: 'idle' }
  | { status: 'uploading'; progress: number; name: string }
  | { status: 'done'; staged: StagedRelease; requestId: string }
  | { status: 'error'; error: ApiError };

function UploadRelease({
  appId,
  list,
  onUploaded,
  onLive,
}: {
  appId: string;
  list: ReleaseList;
  onUploaded: () => void;
  onLive: (release: string) => void;
}) {
  const [up, setUp] = useState<Upload>({ status: 'idle' });
  const [over, setOver] = useState(false);
  const ctrlRef = useRef<AbortController | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const start = async (file: File) => {
    if (ctrlRef.current) return;
    ctrlRef.current = new AbortController();
    const signal = ctrlRef.current.signal;
    setUp({ status: 'uploading', progress: 0, name: file.name });
    const send = () =>
      uploadRelease<StagedRelease>(appId, file, (p) => setUp({ status: 'uploading', progress: p, name: file.name }), signal);
    try {
      let r;
      try {
        r = await send();
      } catch (err) {
        // A refused CSRF check did nothing on the server; refresh the token and send once more.
        if (err instanceof ApiError && err.code === 'csrf_failed' && (await refreshCsrf())) r = await send();
        else throw err;
      }
      setUp({ status: 'done', staged: r.data, requestId: r.requestId });
      onUploaded();
    } catch (err) {
      if (err instanceof DOMException && err.name === 'AbortError') setUp({ status: 'idle' });
      else setUp({ status: 'error', error: err instanceof ApiError ? err : new ApiError(0, '', 'Upload failed.', '') });
    } finally {
      ctrlRef.current = null;
      if (inputRef.current) inputRef.current.value = '';
    }
  };
  const pick = (files: FileList | null | undefined) => {
    const file = files?.[0];
    if (file && file.size > 0) void start(file);
  };
  // The 201 body names the release, not the upload; the listed row with that release id is this upload.
  const uploaded =
    up.status === 'done' ? list.items.find((r) => r.release === up.staged.release && r.state === 'validated') : undefined;
  const busy = up.status === 'uploading';

  return (
    <section class="upload" aria-labelledby="upload-title">
      <h2 id="upload-title" class="visually-hidden">
        Upload a release
      </h2>
      <label class={`dropzone${over ? ' is-over' : ''}${busy ? ' is-busy' : ''}`}>
        {/* The file input covers the whole zone, so a dropped file lands on it natively. */}
        <input
          ref={inputRef}
          class="dropzone-input"
          onDragEnter={() => {
            if (!ctrlRef.current) setOver(true);
          }}
          onDragLeave={() => setOver(false)}
          onDrop={(e) => {
            if (ctrlRef.current) e.preventDefault();
            setOver(false);
          }}
          type="file"
          name="archive"
          accept=".tar,.tar.gz,.tgz,application/x-tar,application/gzip"
          aria-disabled={busy || undefined}
          onClick={(e) => {
            if (ctrlRef.current) e.preventDefault();
          }}
          onChange={(e) => pick(e.currentTarget.files)}
        />
        <span class="dropzone-title">{busy ? `Uploading ${up.name}` : 'Upload a release'}</span>
        <span class="dropzone-sub">
          Drop a <code>.tar</code> or <code>.tar.gz</code> here, or choose one. The server checks every path, size and digest; the
          live release stays as it is.
        </span>
      </label>
      {up.status === 'uploading' && (
        <div class="progress-line">
          <progress max={1} value={up.progress} aria-label="Upload progress" />
          <span aria-hidden="true">{up.progress < 1 ? `${Math.round(up.progress * 100)}%` : ''}</span>
          <button class="button button-small button-quiet" type="button" onClick={() => ctrlRef.current?.abort()}>
            Cancel upload
          </button>
        </div>
      )}
      <div aria-live="polite">
        {up.status === 'uploading' && <p class="small">{up.progress < 1 ? 'Uploading…' : 'Validating on the server…'}</p>}
        {up.status === 'done' && (
          <div class="notice notice-ok notice-row">
            <p>
              <code>{up.staged.release}</code> is ready: {up.staged.file_count} files, {bytes(up.staged.unpacked_bytes)}. The live
              release has not changed. <RequestId id={up.requestId} />
            </p>
            {uploaded && uploaded.release !== list.active_release && (
              <ActivateButton appId={appId} list={list} release={uploaded} onDone={onLive} />
            )}
          </div>
        )}
        {up.status === 'error' && <ErrorNotice error={up.error} />}
      </div>
    </section>
  );
}
