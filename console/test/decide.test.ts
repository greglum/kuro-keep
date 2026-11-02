import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  buildOutput,
  labelProblems,
  labelRow,
  outputSummary,
  parseSchema,
  schemaProblem,
} from '../src/management/decideContract.ts';

const obj = (properties: Record<string, unknown>, extra: Record<string, unknown> = {}) => ({
  type: 'object',
  properties,
  ...extra,
});

test('schemaProblem accepts the server subset and names the first broken rule', () => {
  const ok = obj(
    {
      category: { type: 'string', enum: ['a', 'b'], maxLength: 20 },
      score: { type: 'integer', minimum: 0, maximum: 5 },
      tags: { type: 'array', items: { type: 'string' } },
    },
    { required: ['category'], additionalProperties: false },
  );
  assert.equal(schemaProblem(ok), '');
  const cases: [unknown, RegExp][] = [
    ['x', /^schema must be an object/],
    [{ type: 'date' }, /^schema\.type must be one of/],
    [{ type: 'string', items: {} }, /“items” is not supported for type string/],
    [{ type: 'string', description: 'x'.repeat(501) }, /description must be text of at most 500/],
    [{ type: 'string', enum: [] }, /enum must list 1 to 64/],
    [{ type: 'integer', enum: [1.5] }, /enum values must be of type integer/],
    [{ type: 'string', maxLength: -1 }, /maxLength must be a whole number/],
    [{ type: 'number', minimum: '1' }, /minimum must be a number/],
    [{ type: 'number', minimum: 5, maximum: 1 }, /minimum is above its maximum/],
    [{ type: 'object', properties: null }, /properties must be an object/],
    [obj({ a: { type: 'nope' } }), /^schema\.properties\.a\.type/],
    [obj({ a: { type: 'string' } }, { required: ['b'] }), /required must name each declared property at most once/],
    [obj({ a: { type: 'string' } }, { required: ['a', 'a'] }), /required must name each/],
    [obj({ a: { type: 'string' } }, { required: 'a' }), /required must be a list/],
    [obj({}, { additionalProperties: true }), /additionalProperties may only be false/],
    [{ type: 'array', items: { type: 'object', properties: { x: { type: 1 } } } }, /^schema\.items\.properties\.x\.type/],
  ];
  for (const [schema, problem] of cases) assert.match(schemaProblem(schema), problem, JSON.stringify(schema));

  let deep: unknown = { type: 'string' };
  for (let i = 0; i < 9; i++) deep = { type: 'array', items: deep };
  assert.match(schemaProblem(deep), /nests deeper than 8 levels/);
  const many = Object.fromEntries(Array.from({ length: 65 }, (_, i) => [`p${i}`, { type: 'null' }]));
  assert.match(schemaProblem(obj(many)), /more than 64 properties/);
  assert.match(schemaProblem({ type: 'string', description: 'é'.repeat(9000) }), /at most 16 KiB/);
});

test('parseSchema reports empty text and bad JSON before the rules', () => {
  assert.equal(parseSchema('  ').error, 'Enter a JSON Schema.');
  assert.match(parseSchema('{').error, /^Not valid JSON:/);
  assert.match(parseSchema('{"type":"date"}').error, /type must be one of/);
  assert.deepEqual(parseSchema('{"type":"null"}'), { schema: { type: 'null' }, error: '' });
});

test('labelProblems flags empty, long and duplicate rows, compared trimmed', () => {
  const rows = [labelRow(' yes '), labelRow('yes'), labelRow(''), labelRow('x'.repeat(65))];
  const { byRow, list } = labelProblems(rows);
  assert.equal(list, '');
  assert.equal(byRow.get(rows[0]!.id), undefined);
  assert.match(byRow.get(rows[1]!.id) ?? '', /“yes” is already a label/);
  assert.match(byRow.get(rows[2]!.id) ?? '', /Enter a label/);
  assert.match(byRow.get(rows[3]!.id) ?? '', /At most 64 characters/);
  assert.equal(labelProblems([]).list, 'Add at least one label.');
  assert.equal(labelProblems(Array.from({ length: 65 }, (_, i) => labelRow(`l${i}`))).list, 'At most 64 labels.');
});

test('buildOutput saves trimmed labels or the first problem', () => {
  assert.deepEqual(buildOutput({ kind: 'score', labels: [], schemaText: '' }), { output: { kind: 'score' }, error: '' });
  assert.deepEqual(buildOutput({ kind: 'label', labels: [labelRow(' a '), labelRow('b')], schemaText: '' }).output, {
    kind: 'label',
    labels: ['a', 'b'],
  });
  assert.equal(buildOutput({ kind: 'label', labels: [labelRow('a'), labelRow('a')], schemaText: '' }).error, 'Fix the labels marked below.');
  assert.equal(buildOutput({ kind: 'label', labels: [], schemaText: '' }).error, 'Add at least one label.');
  assert.equal(buildOutput({ kind: 'json', labels: [], schemaText: '' }).error, 'JSON Schema: Enter a JSON Schema.');
});

test('outputSummary describes each contract in one line', () => {
  assert.equal(outputSummary({ kind: 'score' }), 'Score from 0 to 1');
  const nine = Array.from({ length: 10 }, (_, i) => `l${i}`);
  assert.equal(outputSummary({ kind: 'label', labels: nine }), 'Label: l0, l1, l2, l3, l4, l5, l6, l7 and 2 more');
  assert.equal(
    outputSummary({ kind: 'json', schema: obj({ a: { type: 'string' } }, { required: ['a'] }) }),
    'JSON object, 1 property, 1 required',
  );
  assert.equal(outputSummary({ kind: 'json', schema: { type: 'array', items: { type: 'number' } } }), 'JSON array of number');
  assert.equal(outputSummary({ kind: 'json', schema: 'odd' }), 'JSON value');
});
