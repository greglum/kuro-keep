import { test } from 'node:test';
import assert from 'node:assert/strict';
import { buildOutput, labelProblems, labelRow, outputSummary, parseSchema } from '../src/management/decideContract.ts';

const obj = (properties: Record<string, unknown>, extra: Record<string, unknown> = {}) => ({
  type: 'object',
  properties,
  ...extra,
});

test('parseSchema reports empty text and bad JSON before the rules', () => {
  assert.equal(parseSchema('  ').error, 'Enter a JSON Schema.');
  assert.match(parseSchema('{').error, /^Not valid JSON:/);
  assert.deepEqual(parseSchema('{"type":"null"}'), { schema: { type: 'null' }, error: '' });
});

test('labelProblems skips blank lines and flags long and duplicate labels, compared trimmed', () => {
  const rows = [labelRow(' yes '), labelRow('yes'), labelRow(''), labelRow('x'.repeat(65))];
  const { byRow, list } = labelProblems(rows);
  assert.equal(list, '');
  assert.equal(byRow.get(rows[0]!.id), undefined);
  assert.match(byRow.get(rows[1]!.id) ?? '', /“yes” is already a label/);
  assert.equal(byRow.get(rows[2]!.id), undefined);
  assert.match(byRow.get(rows[3]!.id) ?? '', /At most 64 characters/);
  assert.equal(labelProblems([labelRow(' ')]).list, 'Add at least one label.');
  assert.equal(labelProblems(Array.from({ length: 65 }, (_, i) => labelRow(`l${i}`))).list, 'At most 64 labels.');
});

test('buildOutput saves trimmed labels or the first problem', () => {
  assert.deepEqual(buildOutput({ kind: 'score', labels: [], schemaText: '' }), { output: { kind: 'score' }, error: '' });
  assert.deepEqual(
    buildOutput({ kind: 'label', labels: [labelRow(' a '), labelRow(''), labelRow('b')], schemaText: '' }).output,
    {
      kind: 'label',
      labels: ['a', 'b'],
    },
  );
  assert.equal(
    buildOutput({ kind: 'label', labels: [labelRow('a'), labelRow('a')], schemaText: '' }).error,
    'Labels: “a” is already a label.',
  );
  assert.equal(buildOutput({ kind: 'label', labels: [], schemaText: '' }).error, 'Labels: Add at least one label.');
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
