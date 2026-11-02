import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createBody, patchBody } from '../src/management/connectionBody.ts';
import { presetById } from '../src/management/connectionPresets.ts';
import { resourceConfig, withDatabaseRef } from '../src/management/resourceConfig.ts';
import { modelConfig } from '../src/management/modelConfig.ts';
import { sqlSettings, emptyOperation } from '../src/management/sqlConfig.ts';
import { labelRow } from '../src/management/decideContract.ts';

const form = (fields: Record<string, string>) => {
  const f = new FormData();
  for (const [k, v] of Object.entries(fields)) f.set(k, v);
  return f;
};
const problemOf = (r: { problem: string } | { config: unknown }) => ('problem' in r ? r.problem : '');

test('connection create body needs a secret reference and a valid base URL', () => {
  const openai = presetById('openai');
  const ok = createBody(openai, form({ id: 'c', display_name: ' C ', secret: 'env:MW_CONN_X', base_url: 'https://x/v1' }), 'bearer');
  assert.deepEqual(ok, {
    id: 'c',
    display_name: 'C',
    protocol: openai.protocol,
    ...(openai.preset ? { preset: openai.preset } : {}),
    base_url: 'https://x/v1',
    auth: { kind: 'bearer', secret: 'env:MW_CONN_X' },
    allow_private_network: false,
  });
  assert.match(String(createBody(openai, form({ secret: 'sk-live-123' }), 'bearer')), /needs a reference, not the key itself/);
  assert.equal(typeof createBody(openai, form({}), 'none'), 'object');
  assert.match(String(createBody(presetById('vertex_ai'), form({ base_url: 'https://x/v1' }), 'bearer')), /project and location/);
  const bedrock = createBody(presetById('bedrock'), form({ id: 'b', display_name: 'B', region: 'us-west-2' }), 'none');
  assert.deepEqual(Object.keys(bedrock as object).sort(), ['display_name', 'id', 'protocol', 'region']);
});

test('connection edit sends only the changed fields', () => {
  const spec = presetById('generic');
  const c = {
    id: 'c',
    display_name: 'C',
    protocol: 'openai_compatible',
    preset: null,
    base_url: 'http://10.0.0.1/v1',
    region: null,
    api_version: null,
    auth: { kind: 'bearer', secret: { ref: 'env:MW_CONN_OLD', set: true } },
    allow_private_network: true,
    enabled: true,
  } as never;
  const same = { display_name: 'C', base_url: 'http://10.0.0.1/v1', allow_private_network: 'on' };
  assert.equal(patchBody(c, spec, form(same), 'bearer'), 'Nothing to save: no field changed.');
  assert.deepEqual(patchBody(c, spec, form({ ...same, display_name: 'D' }), 'bearer'), { display_name: 'D' });
  assert.deepEqual(patchBody(c, spec, form({ ...same, base_url: '' }), 'bearer'), { base_url: null });
  assert.deepEqual(patchBody(c, spec, form({ ...same, allow_private_network: '' }), 'bearer'), { allow_private_network: false });
  // A new auth kind keeps the stored reference when the secret field is blank.
  assert.deepEqual(patchBody(c, spec, form(same), 'api_key'), { auth: { kind: 'api_key', secret: 'env:MW_CONN_OLD' } });
  assert.match(String(patchBody(c, spec, form({ ...same, secret: 'plain' }), 'bearer')), /needs a reference/);
  // A new header name alone is a change: it is sent with the stored reference.
  const keyed = { ...(c as object), auth: { kind: 'api_key_header', header: 'x-old', secret: { ref: 'env:MW_CONN_OLD', set: true } } } as never;
  assert.equal(patchBody(keyed, spec, form({ ...same, header: 'x-old' }), 'api_key_header'), 'Nothing to save: no field changed.');
  assert.deepEqual(patchBody(keyed, spec, form({ ...same, header: 'x-new' }), 'api_key_header'), {
    auth: { kind: 'api_key_header', secret: 'env:MW_CONN_OLD', header: 'x-new' },
  });
});

test('resource settings must be an object with a database or store reference', () => {
  const input = { configText: '{}', store: null, needsDb: true, databaseUrl: '', currentRef: undefined };
  assert.equal(problemOf(resourceConfig({ ...input, configText: '{' })), 'Settings must be valid JSON.');
  assert.equal(problemOf(resourceConfig({ ...input, configText: '[]' })), 'Settings must be a JSON object.');
  assert.equal(problemOf(resourceConfig(input)), 'The database connection needs a reference.');
  assert.match(problemOf(resourceConfig({ ...input, databaseUrl: 'postgres://u:p@h/db' })), /must be a reference/);
  assert.deepEqual(resourceConfig({ ...input, databaseUrl: ' env:MW_DB ' }), { config: { database_url: 'env:MW_DB' } });
  assert.match(problemOf(resourceConfig({ ...input, databaseUrl: 'env:DATABASE_URL' })), /must be a reference/);
  assert.deepEqual(resourceConfig({ ...input, currentRef: 'file:/run/secrets/db' }), { config: { database_url: 'file:/run/secrets/db' } });
  assert.deepEqual(resourceConfig({ ...input, needsDb: false }), { config: {} });

  const store = (connection: string, protocol: string, cfg: Record<string, unknown> = {}) =>
    resourceConfig({ ...input, configText: JSON.stringify({ database_url: 'env:MW_X', ...cfg }), store: { connection, protocol } });
  assert.equal(problemOf(store('', 'qdrant')), 'Choose a search connection.');
  assert.deepEqual(store('q1', 'qdrant'), { config: { connection: 'q1' } });
  assert.match(problemOf(store('k1', 'bedrock_kb')), /micros_per_query/);
  assert.match(problemOf(store('k1', 'bedrock_kb', { micros_per_query: 1_000_001 })), /micros_per_query/);
  assert.deepEqual(store('k1', 'bedrock_kb', { micros_per_query: 0 }), { config: { micros_per_query: 0, connection: 'k1' } });
});

test('withDatabaseRef refuses a value and keeps the current reference', () => {
  const c: Record<string, unknown> = {};
  assert.equal(withDatabaseRef(c, 'env:9BAD', undefined), 'The database connection must be a reference such as env:MW_NAME or file:/run/secrets/name, not a value.');
  assert.equal(withDatabaseRef(c, '', 'env:MW_OLD'), '');
  assert.equal(c['database_url'], 'env:MW_OLD');
});

test('model resource config checks capabilities, source, contract and pricing', () => {
  const decide = { kind: 'label' as const, labels: [labelRow('yes'), labelRow('no')], schemaText: '' };
  const base = { caps: ['model.generate' as const], connection: 'c1', provider: null, decide, needsPricing: false };
  assert.equal(problemOf(modelConfig(form({}), { ...base, caps: [] })), 'Choose at least one capability.');
  assert.match(problemOf(modelConfig(form({}), { ...base, connection: undefined })), /^Choose a connection/);
  assert.deepEqual(modelConfig(form({ generate_model: ' m ' }), base), { config: { connection: 'c1', generate: { model: 'm' } } });
  assert.match(problemOf(modelConfig(form({}), { ...base, needsPricing: true })), /^This connection sends a key/);
  assert.equal(
    problemOf(modelConfig(form({}), { ...base, connection: undefined, provider: 'bedrock', needsPricing: true })),
    'An inline Bedrock resource needs pricing.',
  );
  assert.match(problemOf(modelConfig(form({ price_in: '1' }), base)), /both the input and the output price/);
  const priced = modelConfig(form({ price_in: '0.1', price_out: '2.5', timeout_secs: '30' }), base);
  assert.deepEqual('config' in priced && [priced.config['pricing'], priced.config['timeout_secs']], [
    { input_micros_per_mtok: 100_000, output_micros_per_mtok: 2_500_000 },
    30,
  ]);
  const inline = modelConfig(form({ endpoint: 'http://f', embed_model: 'e', embed_version: '1', embed_dimensions: '8' }), {
    ...base,
    caps: ['model.embed'],
    connection: undefined,
    provider: 'http_fixture',
  });
  assert.deepEqual(inline, {
    config: { provider: 'http_fixture', endpoint: 'http://f', embed: { model: 'e', version: '1', dimensions: 8 } },
  });
  const bad = { ...decide, labels: [labelRow('a'), labelRow('a')] };
  assert.equal(problemOf(modelConfig(form({}), { ...base, caps: ['model.decide'], decide: bad })), 'Fix the labels marked below.');
  const decided = modelConfig(form({ decide_model: 'd', decide_max_tokens: '64' }), { ...base, caps: ['model.decide'] });
  assert.deepEqual('config' in decided && decided.config['decide'], {
    model: 'd',
    max_tokens: 64,
    output: { kind: 'label', labels: ['yes', 'no'] },
  });
});

test('sql settings come from the form or the JSON view, with the database reference', () => {
  const draft = {
    engine: 'postgres' as const,
    schema: 'facts',
    max_rows: '',
    max_bytes: '',
    timeout_ms: '',
    operations: [{ ...emptyOperation(), name: 'all', sql: 'SELECT 1' }],
  };
  assert.equal(problemOf(sqlSettings({ ...draft, operations: [] }, null, 'env:MW_DB', undefined)), 'Add at least one operation.');
  assert.equal(problemOf(sqlSettings(draft, '[1]', 'env:MW_DB', undefined)), 'Settings must be a valid JSON object.');
  assert.equal(problemOf(sqlSettings(draft, '{', 'env:MW_DB', undefined)), 'Settings must be a valid JSON object.');
  assert.equal(problemOf(sqlSettings(draft, null, '', undefined)), 'The database connection needs a reference.');
  const fromForm = sqlSettings(draft, null, '', 'env:MW_OLD');
  assert.equal('config' in fromForm && fromForm.config['database_url'], 'env:MW_OLD');
  assert.equal('config' in fromForm && fromForm.config['schema'], 'facts');
  assert.deepEqual(sqlSettings(draft, '{"engine":"mysql"}', 'env:MW_DB', undefined), { config: { engine: 'mysql', database_url: 'env:MW_DB' } });
});
