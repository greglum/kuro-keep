import { test } from 'node:test';
import assert from 'node:assert/strict';
import { draftProblem, emptyOperation, emptyParam, paramsEmptyText, statementProblem, type SqlDraft } from '../src/management/sqlConfig.ts';
import { coerce, readParams } from '../src/app/calls.ts';

const op = (sql: string, params = 0) => ({
  ...emptyOperation(),
  name: 'by_region',
  sql,
  params: Array.from({ length: params }, (_, i) => ({ ...emptyParam(), name: `p${i}` })),
});

test('statementProblem applies the server rules in order', () => {
  assert.equal(statementProblem('postgres', op('SELECT $1, $1', 1)), null);
  assert.equal(statementProblem('postgres', op('(VALUES (1))')), null);
  assert.match(statementProblem('postgres', op('SELECT 1; SELECT 2')) ?? '', /one statement/);
  assert.match(statementProblem('postgres', op('SELECT $2', 1)) ?? '', /Uses 2 \$1 placeholders but declares 1 parameter\./);
  assert.match(statementProblem('mysql', op('SELECT ?, ?', 1)) ?? '', /Uses 2 \? placeholders/);
  assert.equal(statementProblem('mysql', op("SELECT '?', ?", 1)), null);
  assert.match(statementProblem('postgres', op('DELETE FROM t')) ?? '', /must start with SELECT, WITH, TABLE, VALUES/);
  assert.match(statementProblem('mysql', op('TABLE t')) ?? '', /must start with SELECT, WITH\./);
  assert.match(statementProblem('postgres', op('WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d')) ?? '', /DELETE is not allowed/);
  assert.match(statementProblem('mysql', op('SELECT a FROM t FOR UPDATE')) ?? '', /UPDATE is not allowed/);
  assert.equal(statementProblem('postgres', op('SELECT "update", \'delete\' FROM t')), null);
});

test('statementProblem counts UTF-8 bytes, as the server does', () => {
  const quoted = (filler: string) => op(`SELECT '${filler}'`);
  assert.equal(statementProblem('postgres', quoted('a'.repeat(9991))), null, '10,000 bytes is allowed');
  assert.match(statementProblem('postgres', quoted('a'.repeat(9992))) ?? '', /up to 10,000 bytes/);
  // 5,005 characters, 10,001 bytes: under the limit by characters, over it by bytes.
  assert.match(statementProblem('postgres', quoted('é'.repeat(4996))) ?? '', /up to 10,000 bytes/);
});

test('draftProblem names the operation and the first refusal', () => {
  const draft = (patch: Partial<SqlDraft>): SqlDraft => ({
    engine: 'postgres',
    schema: 'facts',
    max_rows: '',
    max_bytes: '',
    timeout_ms: '',
    operations: [op('SELECT $1', 1)],
    ...patch,
  });
  assert.equal(draftProblem(draft({})), null);
  assert.match(draftProblem(draft({ schema: 'Facts' })) ?? '', /^Schema/);
  assert.equal(draftProblem(draft({ operations: [] })), 'Add at least one operation.');
  const twice = op('SELECT 1');
  assert.match(draftProblem(draft({ operations: [twice, { ...twice, key: 'other' }] })) ?? '', /^by_region: the name/);
  assert.match(draftProblem(draft({ operations: [{ ...op('SELECT 1'), name: '' }] })) ?? '', /^Operation 1: the name/);
  const longText = op('SELECT $1', 1);
  longText.params[0] = { ...emptyParam(), name: 'q', max_len: '0' };
  assert.match(draftProblem(draft({ operations: [longText] })) ?? '', /text parameter q needs a maximum length/);
});

test('coerce turns form text into the declared parameter type', () => {
  const param = (type: 'text' | 'int' | 'bool' | 'date', required = true) => ({ name: 'n', type, required });
  assert.deepEqual(coerce(param('bool'), 'on'), { value: true });
  assert.deepEqual(coerce(param('bool'), null), { value: false });
  assert.deepEqual(coerce(param('text'), '  '), { error: 'n is required.' });
  assert.deepEqual(coerce(param('text', false), ''), { value: null });
  assert.deepEqual(coerce(param('int'), ' -42 '), { value: -42 });
  assert.deepEqual(coerce(param('int'), '4.2'), { error: 'n must be a whole number.' });
  assert.deepEqual(coerce(param('int'), '9007199254740993'), { error: 'n is too large.' });
  assert.deepEqual(coerce(param('date'), '2026-11-01'), { value: '2026-11-01' });
  assert.deepEqual(coerce(param('date'), '11/01/2026'), { error: 'n must be a date.' });
  assert.deepEqual(coerce(param('text'), ' west '), { value: 'west' });
});

test('readParams reads each parameter under its prefix and stops at the first error', () => {
  const params = [
    { name: 'region', type: 'text' as const, required: true },
    { name: 'limit', type: 'int' as const, required: false },
  ];
  const form = new FormData();
  form.set('dry-region', 'west');
  form.set('region', 'east');
  form.set('dry-limit', '5');
  assert.deepEqual(readParams(form, params, 'dry-'), { params: { region: 'west', limit: 5 } });
  form.set('dry-limit', 'x');
  assert.deepEqual(readParams(form, params, 'dry-'), { error: 'limit must be a whole number.' });
  assert.deepEqual(readParams(new FormData(), params, 'dry-'), { error: 'region is required.' });
});

test('paramsEmptyText shows the empty line only for an operation with no parameters', () => {
  assert.equal(paramsEmptyText([]), 'None. Add one for each placeholder.');
  assert.equal(paramsEmptyText([emptyParam()]), null);
});
