/**
 * Release upload. XHR, not fetch, because only XHR reports upload progress. The body is the raw
 * archive; the server stages and validates it and answers 201 with a StagedRelease. An archive it
 * rejects comes back as an error envelope, never as a 2xx body.
 */
import { ApiError, apiUrl, mutationHeaders } from './api.ts';

export function uploadRelease<T>(
  app: string,
  file: File,
  onProgress: (fraction: number) => void,
  signal: AbortSignal,
): Promise<{ data: T; requestId: string }> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open('POST', apiUrl(`/admin/apps/${encodeURIComponent(app)}/releases`));
    const gzip = /\.(tar\.gz|tgz)$/i.test(file.name);
    xhr.setRequestHeader('content-type', gzip ? 'application/gzip' : 'application/x-tar');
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
      let body: unknown = null;
      try {
        body = JSON.parse(xhr.responseText);
      } catch {
        body = null;
      }
      if (xhr.status >= 200 && xhr.status < 300) {
        resolve({ data: body as T, requestId });
        return;
      }
      const e = (body as { error?: { code?: string; message?: string; request_id?: string } } | null)?.error;
      const err = new ApiError(
        xhr.status,
        e?.code ?? '',
        e?.message ?? `The server answered ${xhr.status} without details.`,
        e?.request_id ?? requestId,
      );
      reject(err);
    });
    xhr.send(file);
  });
}
