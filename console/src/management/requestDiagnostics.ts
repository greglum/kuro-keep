import { ApiError, request } from '../lib/api.ts';
import { href } from '../lib/router.ts';
import type { RequestDetailResponse } from '../lib/types.ts';

export function requestDetailHref(id: string): string {
  return href('operations', 'requests', id.trim());
}

export async function loadRequestDetail(id: string, signal: AbortSignal) {
  if (!/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(id)) {
    throw new ApiError(0, 'validation_failed', 'Enter a request ID in UUID format.', '');
  }
  return request<RequestDetailResponse>(`/admin/requests/${encodeURIComponent(id)}`, { signal });
}
