import { test } from 'node:test';
import assert from 'node:assert/strict';
import { configure } from '../src/lib/api.ts';
import { GOALS, operationsOf, planGrants } from '../src/management/grantPlan.ts';
import {
  activePagedSlice,
  emptyMoreSlice,
  fetchNextPage,
  GROUPS_PAGE_LIMIT,
  loadPagedList,
  MEMBERS_PAGE_LIMIT,
  PageTracker,
  resolvePagedLoad,
} from '../src/management/groupsPaging.ts';

const goal = (id: string) => GOALS.find((g) => g.id === id)!;
const person = { id: 'u1', issuer: 'idp', subject: 'ana', display_name: 'Ana', is_operator: false };
const app = { id: 'a1', display_name: 'App', enabled: true, asset_visibility: 'protected' as const, active_release: null, release_version: 0 };
const res = (id: string, kind: 'model' | 'sql' | 'vector', capabilities: string[] = []) => ({
  id,
  kind,
  display_name: id.toUpperCase(),
  enabled: true,
  current_revision: 1,
  capabilities,
});
const sql = res('db', 'sql', ['sql.query']);
const vec = res('vec', 'vector', ['search.query']);
const emb = res('emb', 'model', ['model.embed']);
const corpus = { id: 'hb', title: 'Handbook', embedding_resource: 'emb', embedding_model: 'm', model_version: '1', dimension: 3 };
const base = { person, app, resource: sql, operation: 'sql.query' as const, corpus: undefined, resources: [sql, vec, emb], manyIssuers: false };
const types = (steps: ReturnType<typeof planGrants>) => steps?.map((s) => `${s.path} ${String(s.body['type'])}`);

test('operationsOf limits the kind to what the resource offers', () => {
  assert.deepEqual(operationsOf(undefined), []);
  assert.deepEqual(operationsOf(res('m', 'model', [])), ['model.generate', 'model.embed', 'model.decide']);
  assert.deepEqual(operationsOf(res('m', 'model', ['model.embed', 'sql.query'])), ['model.embed']);
});

test('planGrants waits for every choice the goal needs', () => {
  assert.equal(planGrants({ ...base, goal: goal('use'), person: undefined }), null);
  assert.equal(planGrants({ ...base, goal: goal('use'), app: undefined }), null);
  assert.equal(planGrants({ ...base, goal: goal('use'), operation: undefined }), null);
  assert.equal(planGrants({ ...base, goal: goal('use'), resource: vec, operation: 'search.query' }), null);
  assert.notEqual(planGrants({ ...base, goal: goal('user_app'), resource: undefined }), null);
  assert.notEqual(planGrants({ ...base, goal: goal('app_resource'), person: undefined }), null);
});

test('planGrants sends exactly the grants each goal names', () => {
  assert.deepEqual(types(planGrants({ ...base, goal: goal('use') })), [
    '/admin/grants user_app',
    '/admin/grants app_resource',
    '/admin/grants user_resource',
  ]);
  assert.deepEqual(types(planGrants({ ...base, goal: goal('user_app') })), ['/admin/grants user_app']);
  assert.deepEqual(types(planGrants({ ...base, goal: goal('publisher') })), ['/admin/grants publisher']);
  assert.deepEqual(types(planGrants({ ...base, goal: goal('app_resource') })), ['/admin/grants app_resource']);
  assert.deepEqual(types(planGrants({ ...base, goal: goal('user_resource') })), ['/admin/grants user_resource']);
  const [open] = planGrants({ ...base, goal: goal('user_app') }) ?? [];
  assert.equal(open?.text, 'ana · Ana can open App (a1)');
  assert.deepEqual(open?.body, { type: 'user_app', principal_id: 'u1', app_id: 'a1' });
});

test('a vector grant brings the corpus grants and the embedding model with it', () => {
  const steps = planGrants({ ...base, goal: goal('use'), resource: vec, operation: 'search.query', corpus });
  assert.deepEqual(types(steps), [
    '/admin/grants user_app',
    '/admin/grants app_resource',
    '/admin/grants user_resource',
    '/admin/corpus-grants app',
    '/admin/corpus-grants user',
    '/admin/grants app_resource',
    '/admin/grants user_resource',
  ]);
  assert.deepEqual(steps?.at(-1)?.body, { type: 'user_resource', principal_id: 'u1', resource_id: 'emb', operation: 'model.embed' });
  assert.equal(steps?.at(-1)?.text, 'ana · Ana can call model.embed on EMB (emb)');
  const appOnly = planGrants({ ...base, goal: goal('app_resource'), resource: vec, operation: 'search.query', corpus });
  assert.deepEqual(types(appOnly), ['/admin/grants app_resource', '/admin/corpus-grants app', '/admin/grants app_resource']);
});

function setupConsole() {
  configure({ mode: 'management', apiBase: '/api/v1', basePath: '/', managementOrigin: '', managementBasePath: '/', workbench: null });
}

test('group and member paging reaches page two and resets when changing group', async (t) => {
  setupConsole();
  const requests: string[] = [];
  t.mock.method(globalThis, 'fetch', async (url: string) => {
    requests.push(url);
    if (url === `/api/v1/admin/groups?limit=${GROUPS_PAGE_LIMIT}`) {
      return Response.json({ items: [{ id: 'g-001' }, { id: 'g-200' }], next_cursor: 'g-200' });
    }
    if (url === `/api/v1/admin/groups?limit=${GROUPS_PAGE_LIMIT}&cursor=g-200`) {
      return Response.json({ items: [{ id: 'g-200' }, { id: 'g-201' }], next_cursor: null });
    }
    if (url === `/api/v1/admin/groups/g-201/members?limit=${MEMBERS_PAGE_LIMIT}`) {
      return Response.json({ items: [{ principal_id: 'm-001' }, { principal_id: 'm-500' }], next_cursor: 'm-500' });
    }
    if (url === `/api/v1/admin/groups/g-201/members?limit=${MEMBERS_PAGE_LIMIT}&cursor=m-500`) {
      return Response.json({ items: [{ principal_id: 'm-501' }], next_cursor: 'm-500' });
    }
    if (url === `/api/v1/admin/groups/g-202/members?limit=${MEMBERS_PAGE_LIMIT}`) {
      return Response.json({ items: [{ principal_id: 'm-900' }], next_cursor: null });
    }
    return new Response(null, { status: 404 });
  });

  const groupTracker = new PageTracker<{ id: string }>();
  groupTracker.reset('groups');
  const g1 = await groupTracker.loadInitial('groups', '/admin/groups', GROUPS_PAGE_LIMIT, (g) => g.id, new AbortController().signal);
  const gSlice1 = activePagedSlice(g1.data, emptyMoreSlice('groups'), 'groups');
  assert.equal(gSlice1.nextCursor, 'g-200');

  let gSlice2 = gSlice1;
  await groupTracker.loadMore(gSlice1, '/admin/groups', GROUPS_PAGE_LIMIT, (g) => g.id, (next) => {
    gSlice2 = next;
  });
  assert.deepEqual(gSlice2.items.map((g) => g.id), ['g-001', 'g-200', 'g-201']);
  assert.equal(gSlice2.nextCursor, null);
  assert.equal(groupTracker.pages, 2);

  const memberTracker = new PageTracker<{ principal_id: string }>();
  memberTracker.reset('group-members:id:g-201');
  const m1 = await memberTracker.loadInitial(
    'group-members:id:g-201',
    '/admin/groups/g-201/members',
    MEMBERS_PAGE_LIMIT,
    (m) => m.principal_id,
    new AbortController().signal,
  );
  const mSlice1 = activePagedSlice(m1.data, emptyMoreSlice('group-members:id:g-201'), 'group-members:id:g-201');
  let mSlice2 = mSlice1;
  await memberTracker.loadMore(mSlice1, '/admin/groups/g-201/members', MEMBERS_PAGE_LIMIT, (m) => m.principal_id, (next) => {
    mSlice2 = next;
  });
  assert.deepEqual(mSlice2.items.map((m) => m.principal_id), ['m-001', 'm-500', 'm-501']);
  // Server echoing the same cursor stops paging instead of looping.
  assert.equal(mSlice2.nextCursor, null);

  // Switching group hides prior group's members during transition and resets paging to page 1.
  const transition = resolvePagedLoad({ status: 'ok', data: m1.data, requestId: 'r1' }, mSlice2, 'group-members:id:g-202');
  assert.deepEqual(transition, { status: 'loading' });
  memberTracker.reset('group-members:id:g-202');
  assert.equal(memberTracker.pages, 1);
  const mOther = await memberTracker.loadInitial(
    'group-members:id:g-202',
    '/admin/groups/g-202/members',
    MEMBERS_PAGE_LIMIT,
    (m) => m.principal_id,
    new AbortController().signal,
  );
  assert.deepEqual(mOther.data.items.map((m) => m.principal_id), ['m-900']);
  assert.equal(requests.length, 5);
});

test('later-page errors preserve loaded rows and allow retrying page two', async (t) => {
  setupConsole();
  let memberPage2Calls = 0;
  t.mock.method(globalThis, 'fetch', async (url: string) => {
    if (url === `/api/v1/admin/groups/g-1/members?limit=${MEMBERS_PAGE_LIMIT}`) {
      return Response.json({ items: [{ principal_id: 'm-001' }], next_cursor: 'm-001' });
    }
    if (url === `/api/v1/admin/groups/g-1/members?limit=${MEMBERS_PAGE_LIMIT}&cursor=m-001`) {
      memberPage2Calls += 1;
      if (memberPage2Calls <= 2) {
        return Response.json({ error: { code: 'unavailable', message: 'Temporary error' } }, { status: 503 });
      }
      return Response.json({ items: [{ principal_id: 'm-501' }], next_cursor: null });
    }
    return new Response(null, { status: 404 });
  });

  // Reloading a two-page list keeps page 1 rows when page 2 fails.
  const reloaded = await loadPagedList<{ principal_id: string }>(
    'group-members:id:g-1',
    '/admin/groups/g-1/members',
    MEMBERS_PAGE_LIMIT,
    2,
    (m) => m.principal_id,
    new AbortController().signal,
  );
  assert.deepEqual(reloaded.data.items.map((m) => m.principal_id), ['m-001']);
  assert.equal(reloaded.data.nextCursor, 'm-001');
  assert.equal(reloaded.data.moreError?.kind, 'unavailable');

  // Interactive page-2 failure keeps loaded rows, and retry succeeds.
  const slice1 = activePagedSlice(reloaded.data, emptyMoreSlice('group-members:id:g-1'), 'group-members:id:g-1');
  const failed = await fetchNextPage(slice1, '/admin/groups/g-1/members', MEMBERS_PAGE_LIMIT, (m) => m.principal_id, new AbortController().signal);
  assert.equal(failed.status, 'error');
  assert.equal(failed.error?.kind, 'unavailable');
  assert.deepEqual(failed.items.map((m) => m.principal_id), ['m-001']);
  assert.equal(failed.nextCursor, 'm-001');

  const recovered = await fetchNextPage(failed, '/admin/groups/g-1/members', MEMBERS_PAGE_LIMIT, (m) => m.principal_id, new AbortController().signal);
  assert.equal(recovered.status, 'idle');
  assert.equal(recovered.error, null);
  assert.deepEqual(recovered.items.map((m) => m.principal_id), ['m-001', 'm-501']);
  assert.equal(recovered.nextCursor, null);
});
