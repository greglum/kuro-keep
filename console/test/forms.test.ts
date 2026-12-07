import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createBody, patchBody } from '../src/management/connectionBody.ts';
import { createUpstreamBody, patchUpstreamBody } from '../src/management/mcpUpstreamBody.ts';
import { presetById } from '../src/management/connectionPresets.ts';
import { resourceConfig } from '../src/management/resourceConfig.ts';
import { modelConfig } from '../src/management/modelConfig.ts';
import { sqlSettings, emptyOperation } from '../src/management/sqlConfig.ts';
import { labelRow } from '../src/management/decideContract.ts';
import { budgetBody, exactDollars, MAX_COST_DOLLARS, reconcileBody, typedUsdToMicros } from '../src/management/accountingBody.ts';
import { ingestSuccessMessage, keyForSubmit, shouldClearKeyOnError } from '../src/management/corpusIngest.ts';

const form = (fields: Record<string, string>) => {
  const f = new FormData();
  for (const [k, v] of Object.entries(fields)) f.set(k, v);
  return f;
};
const problemOf = (r: { problem: string } | { config: unknown }) => ('problem' in r ? r.problem : '');

test('connection create body needs a secret reference', () => {
  const openai = presetById('openai');
  const ok = createBody(
    openai,
    form({ id: 'c', display_name: ' C ', secret: 'env:KUROKEEP_CONN_X', base_url: 'https://x/v1' }),
    'bearer',
  );
  const expected = {
    id: 'c',
    display_name: 'C',
    protocol: openai.protocol,
    ...(openai.preset ? { preset: openai.preset } : {}),
    base_url: 'https://x/v1',
    auth: { kind: 'bearer', secret: 'env:KUROKEEP_CONN_X' },
    allow_private_network: false,
  };
  assert.deepEqual(ok, expected);
  assert.deepEqual(
    createBody(openai, form({ id: 'c', display_name: 'C', secret: 'env:MW_CONN_X', base_url: 'https://x/v1' }), 'bearer'),
    { ...expected, auth: { kind: 'bearer', secret: 'env:MW_CONN_X' } },
  );
  assert.match(
    String(createBody(openai, form({ secret: 'env:KUROGATE_CONN_X' }), 'bearer')),
    /needs a reference/,
  );
  assert.match(String(createBody(openai, form({ secret: 'sk-live-123' }), 'bearer')), /needs a reference, not the key itself/);
  assert.equal(typeof createBody(openai, form({}), 'none'), 'object');
  const bedrock = createBody(presetById('bedrock'), form({ id: 'b', display_name: 'B', region: 'us-west-2' }), 'none');
  assert.deepEqual(Object.keys(bedrock as object).sort(), ['display_name', 'id', 'protocol', 'region']);
  const kb = presetById('bedrock_kb');
  assert.deepEqual(
    createBody(kb, form({ id: 'kb', display_name: 'KB', region: 'us-west-2', allow_private_network: 'on' }), 'none'),
    { id: 'kb', display_name: 'KB', protocol: 'bedrock_kb', preset: 'bedrock_kb', region: 'us-west-2' },
  );
  assert.deepEqual(
    createBody(
      kb,
      form({
        id: 'kb',
        display_name: 'KB',
        region: 'us-west-2',
        base_url: 'https://vpce-1.bedrock-agent-runtime.us-west-2.vpce.amazonaws.com',
        allow_private_network: 'on',
      }),
      'none',
    ),
    {
      id: 'kb',
      display_name: 'KB',
      protocol: 'bedrock_kb',
      preset: 'bedrock_kb',
      region: 'us-west-2',
      base_url: 'https://vpce-1.bedrock-agent-runtime.us-west-2.vpce.amazonaws.com',
      allow_private_network: true,
    },
  );
});

test('bedrock_kb edit supports optional endpoint override while bedrock model stays region-only', () => {
  const kbSpec = presetById('bedrock_kb');
  const kb = {
    id: 'kb',
    display_name: 'KB',
    protocol: 'bedrock_kb',
    preset: 'bedrock_kb',
    base_url: 'https://vpce-1.bedrock-agent-runtime.us-west-2.vpce.amazonaws.com',
    region: 'us-west-2',
    api_version: null,
    auth: { kind: 'none', secret: null },
    allow_private_network: true,
    enabled: true,
  } as never;
  const same = {
    display_name: 'KB',
    region: 'us-west-2',
    base_url: 'https://vpce-1.bedrock-agent-runtime.us-west-2.vpce.amazonaws.com',
    allow_private_network: 'on',
  };
  assert.equal(patchBody(kb, kbSpec, form(same), 'none'), 'Nothing to save: no field changed.');
  // Clearing base_url also clears allow_private_network even if the checkbox value remained 'on'.
  assert.deepEqual(patchBody(kb, kbSpec, form({ ...same, base_url: '' }), 'none'), {
    base_url: null,
    allow_private_network: false,
  });
  // Bedrock model connection remains region-only on edit.
  const model = { ...kb, protocol: 'bedrock', preset: null, base_url: null, allow_private_network: false } as never;
  assert.deepEqual(
    patchBody(
      model,
      presetById('bedrock'),
      form({ display_name: 'KB', region: 'us-east-1', base_url: 'https://ignored.example', allow_private_network: 'on' }),
      'none',
    ),
    { region: 'us-east-1' },
  );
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
  const keyed = {
    ...(c as object),
    auth: { kind: 'api_key_header', header: 'x-old', secret: { ref: 'env:MW_CONN_OLD', set: true } },
  } as never;
  assert.equal(
    patchBody(keyed, spec, form({ ...same, header: 'x-old' }), 'api_key_header'),
    'Nothing to save: no field changed.',
  );
  assert.deepEqual(patchBody(keyed, spec, form({ ...same, header: 'x-new' }), 'api_key_header'), {
    auth: { kind: 'api_key_header', secret: 'env:MW_CONN_OLD', header: 'x-new' },
  });
});

test('an MCP upstream sends a bearer reference, never a token, and an edit only what changed', () => {
  const draft = {
    id: ' up-a ',
    display_name: ' A ',
    endpoint_url: ' https://mcp.example.test/mcp ',
    kind: 'bearer' as const,
    secret: ' env:KUROKEEP_CONN_UP ',
    allow_private_network: false,
  };
  assert.deepEqual(createUpstreamBody(draft), {
    body: {
      id: 'up-a',
      display_name: 'A',
      endpoint_url: 'https://mcp.example.test/mcp',
      auth: { kind: 'bearer', secret: 'env:KUROKEEP_CONN_UP' },
      allow_private_network: false,
    },
  });
  for (const secret of ['sk-live-123', '', 'env:DATABASE_URL', 'file:/run/../token']) {
    const r = createUpstreamBody({ ...draft, secret });
    assert.ok('problem' in r && r.field === '/auth/secret', secret);
    assert.ok(secret === '' || !r.problem.includes(secret), 'the typed text is not echoed');
  }
  // Auth none drops a reference left in the field.
  const none = createUpstreamBody({ ...draft, kind: 'none' });
  assert.deepEqual('body' in none && none.body['auth'], { kind: 'none' });

  const u = {
    id: 'up-a',
    display_name: 'A',
    endpoint_url: 'https://mcp.example.test/mcp',
    auth: { kind: 'bearer' as const, secret: { ref: 'env:KUROKEEP_CONN_UP', set: true } },
    allow_private_network: false,
    enabled: false,
    updated_at: '2026-11-30T00:00:00Z',
  };
  const same = { ...draft, secret: '' };
  assert.deepEqual(patchUpstreamBody(u, same), { problem: 'Nothing to save: no field changed.', field: '' });
  // The ID is never sent, and a blank reference keeps the stored one.
  assert.deepEqual(patchUpstreamBody(u, { ...same, id: 'other', display_name: 'B' }), { body: { display_name: 'B' } });
  // A stored name with spaces is untouched, so an endpoint edit cannot overwrite another rename.
  assert.deepEqual(
    patchUpstreamBody({ ...u, display_name: ' A ' }, { ...same, display_name: ' A ', endpoint_url: 'https://b.example.test/mcp' }),
    { body: { endpoint_url: 'https://b.example.test/mcp' } },
  );
  assert.deepEqual(patchUpstreamBody(u, { ...same, secret: 'file:/run/conn/token' }), {
    body: { auth: { kind: 'bearer', secret: 'file:/run/conn/token' } },
  });
  assert.deepEqual(patchUpstreamBody(u, { ...same, kind: 'none' }), { body: { auth: { kind: 'none' } } });
  const open = { ...u, auth: { kind: 'none' as const, secret: null } };
  assert.ok('problem' in patchUpstreamBody(open, same), 'bearer needs a reference when none is stored');
});

test('resource settings must be an object with a database or store reference', () => {
  const input = { configText: '{}', store: null, databaseUrl: '', currentRef: undefined };
  assert.equal(problemOf(resourceConfig({ ...input, configText: '{' })), 'Settings must be valid JSON.');
  assert.equal(problemOf(resourceConfig({ ...input, configText: '[]' })), 'Settings must be a JSON object.');
  assert.equal(problemOf(resourceConfig(input)), 'The database connection needs a reference.');
  assert.match(problemOf(resourceConfig({ ...input, databaseUrl: 'postgres://u:p@h/db' })), /must be a reference/);
  assert.deepEqual(resourceConfig({ ...input, databaseUrl: ' env:KUROKEEP_DB ' }), {
    config: { database_url: 'env:KUROKEEP_DB' },
  });
  assert.match(problemOf(resourceConfig({ ...input, databaseUrl: ' env:KUROGATE_DB ' })), /must be a reference/);
  assert.deepEqual(resourceConfig({ ...input, databaseUrl: ' env:MW_DB ' }), { config: { database_url: 'env:MW_DB' } });
  assert.match(problemOf(resourceConfig({ ...input, databaseUrl: 'env:DATABASE_URL' })), /must be a reference/);
  assert.deepEqual(resourceConfig({ ...input, currentRef: 'file:/run/secrets/db' }), {
    config: { database_url: 'file:/run/secrets/db' },
  });
  assert.match(
    problemOf(resourceConfig({ ...input, currentRef: 'env:KUROKEEP_DB', writerDatabaseUrl: 'postgres://u:p@h/db' })),
    /writer database connection must be a reference/,
  );
  assert.deepEqual(
    resourceConfig({ ...input, currentRef: 'env:KUROKEEP_DB', writerDatabaseUrl: ' env:KUROKEEP_WRITER ' }),
    { config: { database_url: 'env:KUROKEEP_DB', writer_database_url: 'env:KUROKEEP_WRITER' } },
  );
  assert.deepEqual(
    resourceConfig({ ...input, currentRef: 'env:MW_DB', currentWriterRef: 'env:MW_WRITER' }),
    { config: { database_url: 'env:MW_DB', writer_database_url: 'env:MW_WRITER' } },
  );
  assert.deepEqual(
    resourceConfig({
      ...input,
      currentRef: 'env:MW_DB',
      currentWriterRef: 'env:MW_WRITER',
      clearWriterRef: true,
    }),
    { config: { database_url: 'env:MW_DB' } },
  );

  const store = (connection: string, protocol: string, cfg: Record<string, unknown> = {}) =>
    resourceConfig({
      ...input,
      configText: JSON.stringify({ database_url: 'env:MW_X', writer_database_url: 'env:MW_W', ...cfg }),
      store: { connection, protocol },
    });
  assert.equal(problemOf(store('', 'qdrant')), 'Choose a search connection.');
  assert.deepEqual(store('q1', 'qdrant'), { config: { connection: 'q1' } });
  assert.match(problemOf(store('k1', 'bedrock_kb')), /micros_per_query/);
  assert.match(problemOf(store('k1', 'bedrock_kb', { micros_per_query: 1_000_001 })), /micros_per_query/);
  assert.deepEqual(store('k1', 'bedrock_kb', { micros_per_query: 0 }), { config: { micros_per_query: 0, connection: 'k1' } });
});

test('model resource config checks capabilities, source, contract and pricing', () => {
  const decide = { kind: 'label' as const, labels: [labelRow('yes'), labelRow('no')], schemaText: '' };
  const base = { caps: ['model.generate' as const], connection: 'c1', provider: null, decide, needsPricing: false };
  assert.equal(problemOf(modelConfig(form({}), { ...base, caps: [] })), 'Choose at least one capability.');
  assert.match(problemOf(modelConfig(form({}), { ...base, connection: undefined })), /^Choose a connection/);
  assert.deepEqual(modelConfig(form({ generate_model: ' m ' }), base), {
    config: { connection: 'c1', generate: { model: 'm' } },
  });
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
  assert.equal(
    problemOf(modelConfig(form({}), { ...base, caps: ['model.decide'], decide: bad })),
    'Labels: “a” is already a label.',
  );
  const decided = modelConfig(form({ decide_model: 'd', decide_max_tokens: '64' }), { ...base, caps: ['model.decide'] });
  assert.deepEqual('config' in decided && decided.config['decide'], {
    model: 'd',
    max_tokens: 64,
    output: { kind: 'label', labels: ['yes', 'no'] },
  });
});

test('sql settings come from the form, with the database reference', () => {
  const draft = {
    engine: 'postgres' as const,
    schema: 'facts',
    max_rows: '',
    max_bytes: '',
    timeout_ms: '',
    operations: [{ ...emptyOperation(), name: 'all', sql: 'SELECT 1' }],
  };
  assert.equal(problemOf(sqlSettings(draft, '', undefined)), 'The database connection needs a reference.');
  const fromForm = sqlSettings(draft, '', 'env:MW_OLD');
  assert.equal('config' in fromForm && fromForm.config['database_url'], 'env:MW_OLD');
  assert.equal('config' in fromForm && fromForm.config['schema'], 'facts');
});

test('money forms: a blank cost is no limit or the resource rates, and dollars become micros', () => {
  const budget = { token_limit: '5000', max_concurrent: '2' };
  // Blank must never become a $0 limit, which would refuse every paid call.
  assert.deepEqual(budgetBody(form({ ...budget, cost: ' ' })), { token_limit: 5000, cost_limit_micros: null, max_concurrent: 2 });
  assert.equal(budgetBody(form({ ...budget, cost: '0' })).cost_limit_micros, 0);
  assert.equal(budgetBody(form({ ...budget, cost: '1.005' })).cost_limit_micros, 1_005_000, 'rounded, not 1004999.9999999999');
  // The typed digits decide a large amount: binary floating point made this one micro high.
  assert.equal(budgetBody(form({ ...budget, cost: '8589934592.03' })).cost_limit_micros, 8_589_934_592_030_000);
  // The per-user allowance form calls the parser directly.
  assert.equal(typedUsdToMicros('8589934592.03'), 8_589_934_592_030_000);

  const filled = form({ reason: ' checked the usage page ', input_tokens: '10', output_tokens: '20', cost: '0.25' });
  assert.deepEqual(reconcileBody('settled', filled), {
    to: 'settled',
    reason: 'checked the usage page',
    input_tokens: 10,
    output_tokens: 20,
    cost_micros: 250_000,
  });
  const unpriced = reconcileBody('settled', form({ reason: 'r', input_tokens: '1', output_tokens: '2', cost: '' }));
  assert.equal('cost_micros' in unpriced, false, 'a blank cost prices the tokens at the resource rates');
  assert.deepEqual(reconcileBody('released_no_charge', filled), { to: 'released_no_charge', reason: 'checked the usage page' });
  const free = reconcileBody('settled', form({ reason: 'r', input_tokens: '1', output_tokens: '2', cost: '0' }));
  assert.equal(free.cost_micros, 0, 'an entered $0 is an exact amount, not a blank');
  // The typed digits decide the charge: binary floating point made this one micro high. Review shows
  // the same frozen body that Confirm sends, so it must read back as the typed amount.
  const large = reconcileBody('settled', form({ reason: 'r', input_tokens: '1', output_tokens: '2', cost: '8589934592.000001' }));
  assert.equal(large.cost_micros, 8_589_934_592_000_001);
  assert.equal(exactDollars(large.cost_micros!), '$8589934592.000001');
  // Exponents and signed ties round half up, as Math.round does.
  for (const [cost, micros] of [['5e-7', 1], ['-5e-7', -0], ['-5.1e-7', -1]] as const) {
    assert.equal(reconcileBody('settled', form({ reason: 'r', cost })).cost_micros, micros, cost);
  }
  assert.equal(exactDollars(0), '$0.00');
  assert.equal(exactDollars(12_345), '$0.012345');
  assert.equal(exactDollars(8_589_934_592_000_001), '$8589934592.000001');
  // An unchanged allowance save sends the stored micros: the prefill is exact, up to the field's max.
  for (const micros of [0, 12_345, 9_000_000_000_000_001, MAX_COST_DOLLARS * 1_000_000]) {
    const cost = exactDollars(micros, '');
    assert.equal(budgetBody(form({ ...budget, cost })).cost_limit_micros, micros, cost);
  }
});

test('corpus ingest retains idempotency key across unchanged retries unless key itself is rejected', () => {
  let seq = 0;
  const gen = () => `v1.100.key${++seq}`;
  const first = keyForSubmit(null, '{"corpus":"c1","doc":"d1"}', gen);
  assert.equal(first.key, 'v1.100.key1');
  // Unchanged payload reuses the same key.
  assert.equal(keyForSubmit(first, '{"corpus":"c1","doc":"d1"}', gen).key, 'v1.100.key1');
  // Changed payload generates a fresh key.
  assert.equal(keyForSubmit(first, '{"corpus":"c1","doc":"d2"}', gen).key, 'v1.100.key2');

  assert.equal(shouldClearKeyOnError({ code: 'key_expired' }), true);
  assert.equal(shouldClearKeyOnError({ code: 'idempotency_conflict' }), true);
  // Post-charge 404/422/5xx/network errors MUST retain the key so retrying can resume.
  assert.equal(shouldClearKeyOnError({ code: 'validation_failed' }), false);
  assert.equal(shouldClearKeyOnError({ code: 'not_found' }), false);
  assert.equal(shouldClearKeyOnError({ code: 'forbidden' }), false);
  assert.equal(shouldClearKeyOnError({ code: 'conflict' }), false);
  assert.equal(shouldClearKeyOnError({ code: 'unavailable' }), false);

  assert.match(ingestSuccessMessage({ corpus: 'c1', document_id: 'd1', chunks: 3 }, 'x', 'y'), /Ingested d1 \(3 chunks\) into c1/);
  assert.match(
    ingestSuccessMessage({ corpus: 'c1', document_id: 'd1', chunks: 3, duplicate: true, resumed: true }, 'x', 'y'),
    /Resumed and saved d1 \(3 chunks\) into c1/,
  );
  assert.match(
    ingestSuccessMessage({ duplicate: true }, 'c1', 'd1'),
    /Already ingested d1 into c1/,
  );
});
