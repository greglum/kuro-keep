/** Release list reading shared by the overview and an app's page. */
import { request, requestAll, type Page } from '../lib/api.ts';
import type { Load } from '../lib/loadState.ts';
import type { App, Me, Release } from '../lib/types.ts';

export interface ReleaseList {
  items: Release[];
  active_release: string | null;
  release_version: number;
}

export const stateLabel: Record<Release['state'], string> = {
  staged: 'Staged',
  validated: 'Ready',
  retired: 'Retired',
  rejected: 'Rejected',
};

const appPath = (appId: string) => `/admin/apps/${encodeURIComponent(appId)}`;

/** Every upload, newest first, with the app's active release and version as the first page read them. */
export async function loadReleases(appId: string, signal: AbortSignal): Promise<{ data: ReleaseList; requestId: string }> {
  const head: Omit<ReleaseList, 'items'>[] = [];
  const all = await requestAll<Release, ReleaseList & Page<Release>>(`${appPath(appId)}/releases`, { signal }, (page) => {
    if (head.length === 0) head.push({ active_release: page.active_release, release_version: page.release_version });
  });
  const first = head[0] ?? { active_release: null, release_version: 0 };
  return { data: { ...first, items: all.data.items }, requestId: all.requestId };
}

/** Whether an upload is the app's currently active live release. */
export function isLiveRelease(r: Pick<Release, 'release' | 'state'>, activeRelease: string | null): boolean {
  return r.release != null && r.state === 'validated' && r.release === activeRelease;
}

/** The live release's own upload: a rejected re-upload can carry the same release ID. */
export function activeOf(list: ReleaseList): Release | undefined {
  return list.items.find((r) => isLiveRelease(r, list.active_release));
}

/**
 * Whether upload `a` came after upload `b`. Times are whole seconds, so two uploads in the same
 * second tie; the server lists newest first, so the list order breaks the tie.
 */
function newer(list: ReleaseList, a: Release, b: Release): boolean {
  const at = a.created_at ?? 0;
  const bt = b.created_at ?? 0;
  if (at !== bt) return at > bt;
  const ia = list.items.findIndex((x) => x.upload_id === a.upload_id);
  const ib = list.items.findIndex((x) => x.upload_id === b.upload_id);
  return ia >= 0 && ib >= 0 && ia < ib;
}

/** Older than the active release: activating it is a rollback. */
export function isRollback(list: ReleaseList, r: Release): boolean {
  const active = activeOf(list);
  return Boolean(active?.created_at && r.created_at && newer(list, active, r));
}

/** The newest validated release that is newer than the live one: the next thing to publish. */
export function readyRelease(list: ReleaseList): Release | null {
  const active = activeOf(list);
  return list.items
    .filter((r) => r.state === 'validated' && r.release && r.release !== list.active_release)
    .filter((r) => !active?.created_at || newer(list, r, active))
    .reduce<Release | null>((best, r) => (!best || newer(list, r, best) ? r : best), null);
}

/** Activation carries the version the list was read at, so two operators cannot overwrite each other. */
export function activate(appId: string, release: string, expected_version: number) {
  return request<unknown>(`${appPath(appId)}/activate`, { method: 'POST', body: { release, expected_version } });
}

export function retire(appId: string, release: string) {
  return request<Release>(`${appPath(appId)}/releases/${encodeURIComponent(release)}/retire`, { method: 'POST' });
}

/** An app page's gate: `known` lets its releases load, `missing` shows "not found". Releases load
 *  only for an app known to exist, so an unknown ID never sends a request that 404s. An operator's
 *  app is known once the app list has loaded and holds it; a publisher's, when it is one of theirs. */
export function appPresence(me: Pick<Me, 'is_operator' | 'publisher_apps'>, appId: string, app: Load<App | null>) {
  if (!me.is_operator) {
    const known = me.publisher_apps.includes(appId);
    return { known, missing: !known };
  }
  const loaded = app.status === 'ok';
  return { known: loaded && app.data !== null, missing: loaded && app.data === null };
}
