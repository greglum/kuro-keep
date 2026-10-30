/**
 * Release upload, activation, rollback and retirement for one app. Activation sends the
 * `expected_version` the list was read at, so two operators cannot silently overwrite each other.
 */
import { useRef, useState } from 'preact/hooks';
import { ApiError, request } from '../lib/api.ts';
import { bytes, when } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { Release } from '../lib/types.ts';
import { uploadRelease } from '../lib/upload.ts';
import { Section } from '../components/Page.tsx';
import { ActionStatus, Empty, ErrorNotice, RequestId, Show } from '../components/State.tsx';
import { Dialog } from '../components/Dialog.tsx';
import { PreviewLauncher } from './Preview.tsx';

interface ReleaseList {
  items: Release[];
  active_release: string | null;
  release_version: number;
}

const stateLabel: Record<Release['state'], string> = {
  staged: 'Staged',
  validated: 'Ready',
  active: 'Active',
  retired: 'Retired',
  rejected: 'Rejected',
};

type Pending = { kind: 'activate' | 'retire'; release: Release } | null;

export function ReleasesPanel({
  appId,
  canPreview,
  version,
  onChange,
}: {
  appId: string;
  canPreview: boolean;
  version: number;
  onChange: () => void;
}) {
  const path = `/admin/apps/${encodeURIComponent(appId)}`;
  const [list] = useLoad(`releases-${appId}-${version}`, (signal) =>
    request<ReleaseList>(`${path}/releases`, { signal, query: { limit: 200 } }),
  );
  const [pending, setPending] = useState<Pending>(null);
  const [activate, runActivate, resetActivate] = useAction(
    (release: string, expected_version: number) =>
      request<unknown>(`${path}/activate`, { method: 'POST', body: { release, expected_version } }),
    () => {
      setPending(null);
      onChange();
    },
  );
  const [retire, runRetire, resetRetire] = useAction(
    (release: string) => request<Release>(`${path}/releases/${encodeURIComponent(release)}/retire`, { method: 'POST' }),
    () => {
      setPending(null);
      onChange();
    },
  );

  return (
    <>
      <UploadRelease appId={appId} onDone={onChange} />
      <Section title="Releases">
        <Show load={list} label="Loading releases">
          {(data) => {
            const active = data.items.find((r) => r.release === data.active_release);
            const isRollback = (r: Release) => Boolean(active?.created_at && r.created_at && r.created_at < active.created_at);
            return (
              <>
                <p>
                  Active release: {data.active_release ? <code>{data.active_release}</code> : <span class="dim">none yet</span>}.
                  Activation version {data.release_version}.
                </p>
                {data.items.length === 0 ? (
                  <Empty>
                    <p>No releases yet. Upload a built archive above.</p>
                  </Empty>
                ) : (
                  <div class="table-wrap" role="region" aria-label="Releases table" tabIndex={0}>
                    <table>
                      <thead>
                        <tr>
                          <th scope="col">Release</th>
                          <th scope="col">State</th>
                          <th scope="col">Uploaded</th>
                          <th scope="col">Size</th>
                          <th scope="col">Actions</th>
                        </tr>
                      </thead>
                      <tbody>
                        {data.items.map((r) => {
                          const isActive = r.release === data.active_release;
                          return (
                            <tr key={r.upload_id}>
                              <th scope="row">
                                {r.release ? <code>{r.release}</code> : <span class="dim">Unnamed upload</span>}
                              </th>
                              <td>
                                <span class={`badge badge-${isActive ? 'ok' : r.state === 'rejected' ? 'bad' : 'off'}`}>
                                  {isActive ? 'Active' : stateLabel[r.state]}
                                </span>
                                {r.reason && <p class="small">{r.reason}</p>}
                              </td>
                              <td>{when(r.created_at)}</td>
                              <td>
                                {bytes(r.unpacked_bytes)}
                                {r.file_count != null && <span class="dim"> · {r.file_count} files</span>}
                              </td>
                              <td class="actions">
                                {!isActive && r.state === 'validated' && (
                                  <button
                                    type="button"
                                    class="button button-small"
                                    onClick={() => {
                                      resetActivate();
                                      setPending({ kind: 'activate', release: r });
                                    }}
                                  >
                                    {isRollback(r) ? 'Roll back to this' : 'Activate'}
                                  </button>
                                )}
                                {!isActive && r.state === 'validated' && (
                                  <button
                                    type="button"
                                    class="button button-small"
                                    onClick={() => {
                                      resetRetire();
                                      setPending({ kind: 'retire', release: r });
                                    }}
                                  >
                                    Retire
                                  </button>
                                )}
                              </td>
                            </tr>
                          );
                        })}
                      </tbody>
                    </table>
                  </div>
                )}
                <Dialog
                  open={pending != null}
                  title={pending?.kind === 'retire' ? 'Retire release' : 'Activate release'}
                  onClose={() => setPending(null)}
                >
                  {pending?.kind === 'activate' && (
                    <form
                      method="dialog"
                      class="form"
                      onSubmit={(e) => {
                        e.preventDefault();
                        void runActivate(pending.release.release ?? '', data.release_version);
                      }}
                    >
                      <p>
                        Serve <code>{pending.release.release}</code> instead of{' '}
                        {data.active_release ? <code>{data.active_release}</code> : 'nothing'}. Pages already open keep their
                        pinned files. Grants, credentials and resource settings do not change.
                      </p>
                      <ActionStatus state={activate} pending="Activating" />
                      <div class="form-actions">
                        <button type="submit" class="button button-primary" disabled={activate.status === 'pending'}>
                          {isRollback(pending.release) ? 'Roll back' : 'Activate'}
                        </button>
                        <button type="button" class="button" onClick={() => setPending(null)}>
                          Cancel
                        </button>
                      </div>
                    </form>
                  )}
                  {pending?.kind === 'retire' && (
                    <form
                      class="form"
                      onSubmit={(e) => {
                        e.preventDefault();
                        void runRetire(pending.release.release ?? '');
                      }}
                    >
                      <p>
                        Retire <code>{pending.release.release}</code>? Its pinned files stop loading, and it can no longer be
                        activated.
                      </p>
                      <ActionStatus state={retire} pending="Retiring" />
                      <div class="form-actions">
                        <button type="button" class="button" onClick={() => setPending(null)}>
                          Cancel
                        </button>
                        <button type="submit" class="button button-danger" disabled={retire.status === 'pending'}>
                          Retire release
                        </button>
                      </div>
                    </form>
                  )}
                </Dialog>
                {canPreview && (
                  <PreviewLauncher
                    appId={appId}
                    releases={data.items.filter((r) => r.state === 'validated' || r.state === 'active').flatMap((r) => (r.release ? [r.release] : []))}
                  />
                )}
              </>
            );
          }}
        </Show>
      </Section>
    </>
  );
}

type Upload =
  | { status: 'idle' }
  | { status: 'uploading'; progress: number }
  | { status: 'done'; release: Release; requestId: string }
  | { status: 'error'; error: ApiError };

function UploadRelease({ appId, onDone }: { appId: string; onDone: () => void }) {
  const [up, setUp] = useState<Upload>({ status: 'idle' });
  const ctrlRef = useRef<AbortController | null>(null);
  const start = async (file: File) => {
    ctrlRef.current = new AbortController();
    setUp({ status: 'uploading', progress: 0 });
    try {
      const r = await uploadRelease<Release>(
        appId,
        file,
        (p) => setUp({ status: 'uploading', progress: p }),
        ctrlRef.current.signal,
      );
      setUp({ status: 'done', release: r.data, requestId: r.requestId });
      onDone();
    } catch (err) {
      if (err instanceof DOMException && err.name === 'AbortError') setUp({ status: 'idle' });
      else setUp({ status: 'error', error: err instanceof ApiError ? err : new ApiError(0, '', 'Upload failed.', '') });
    }
  };
  return (
    <Section title="Upload a release">
      <form
        class="form"
        onSubmit={(e) => {
          e.preventDefault();
          const file = new FormData(e.currentTarget).get('archive');
          if (file instanceof File && file.size > 0) void start(file);
        }}
      >
        <label class="field">
          <span>Release archive</span>
          <input type="file" name="archive" required accept=".tar,.tar.gz,.tgz,application/x-tar,application/gzip" />
          <small>
            A <code>.tar</code> or <code>.tar.gz</code> with <code>manifest.json</code> at its root. The server checks every path,
            size and digest before the release can be activated.
          </small>
        </label>
        <div class="form-actions">
          <button class="button button-primary" type="submit" disabled={up.status === 'uploading'}>
            Upload and validate
          </button>
          {up.status === 'uploading' && (
            <button class="button" type="button" onClick={() => ctrlRef.current?.abort()}>
              Cancel upload
            </button>
          )}
        </div>
        <div aria-live="polite">
          {up.status === 'uploading' && (
            <p class="progress-line">
              <label>
                {up.progress < 1 ? 'Uploading' : 'Validating on the server'} <progress max={1} value={up.progress} />{' '}
                {Math.round(up.progress * 100)}%
              </label>
            </p>
          )}
          {up.status === 'done' &&
            (up.release.state === 'rejected' ? (
              <div class="notice notice-warn">
                <p class="notice-title">Release {up.release.release} was rejected</p>
                <p>{up.release.reason ?? 'The server gave no reason.'}</p>
                <p class="notice-meta">
                  <RequestId id={up.requestId} />
                </p>
              </div>
            ) : (
              <div class="notice notice-ok">
                <p>
                  Release <code>{up.release.release}</code> is {stateLabel[up.release.state].toLowerCase()}. The live release has
                  not changed. <RequestId id={up.requestId} />
                </p>
              </div>
            ))}
          {up.status === 'error' && <ErrorNotice error={up.error} />}
        </div>
      </form>
    </Section>
  );
}
