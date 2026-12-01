import { test } from 'node:test';
import assert from 'node:assert/strict';
import { GOALS, operationsOf, planGrants } from '../src/management/grantPlan.ts';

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
