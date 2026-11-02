/**
 * Release upload. XHR, not fetch, because only XHR reports upload progress. The body is the raw
 * archive; the server stages and validates it and answers 201 with a StagedRelease. An archive it
 * rejects comes back as an error envelope, never as a 2xx body.
 */
import { ApiError, apiUrl, mutationHeaders } from './api.ts';

/** The archive's media type, from its file name. */
export function archiveType(name: string): string {
  return /\.(tar\.gz|tgz)$/i.test(name) ? 'application/gzip' : 'application/x-tar';
}

/** A refused upload as an ApiError, from the envelope when the body is one. */
export function uploadError(status: number, responseText: string, requestId: string): ApiError {
  let body: unknown = null;
  try {
    body = JSON.parse(responseText);
  } catch {
    body = null;
  }
  const e = (body as { error?: { code?: string; message?: string; request_id?: string; field?: string; fix?: string } } | null)
    ?.error;
  const message = e?.message ?? `The server answered ${status} without details.`;
  return new ApiError(status, e?.code ?? '', message, e?.request_id ?? requestId, { field: e?.field ?? '', fix: e?.fix ?? '' });
}

export function uploadRelease<T>(
  app: string,
  file: File,
  onProgress: (fraction: number) => void,
  signal: AbortSignal,
): Promise<{ data: T; requestId: string }> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open('POST', apiUrl(`/admin/apps/${encodeURIComponent(app)}/releases`));
    xhr.setRequestHeader('content-type', archiveType(file.name));
    xhr.setRequestHeader('accept', 'application/json');
    for (const [k, v] of Object.entries(mutationHeaders())) xhr.setRequestHeader(k, v);
    xhr.upload.addEventListener('progress', (e) => {
      if (e.lengthComputable) onProgress(e.loaded / e.total);
    });
    signal.addEventListener('abort', () => xhr.abort());
    xhr.addEventListener('abort', () => reject(new DOMException('Upload cancelled', 'AbortError')));
    xhr.addEventListener('error', () =>
      reject(new ApiError(0, 'unavailable', 'The upload could not reach the server. Try again.', '')),
    );
    xhr.addEventListener('load', () => {
      const requestId = xhr.getResponseHeader('x-mw-request-id') ?? '';
      if (xhr.status >= 200 && xhr.status < 300) {
        let body: unknown = null;
        try {
          body = JSON.parse(xhr.responseText);
        } catch {
          body = null;
        }
        resolve({ data: body as T, requestId });
        return;
      }
      reject(uploadError(xhr.status, xhr.responseText, requestId));
    });
    xhr.send(file);
  });
}
