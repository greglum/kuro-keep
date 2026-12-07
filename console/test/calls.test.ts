import { test } from 'node:test';
import assert from 'node:assert/strict';
import { coerce, positiveInt, readParams } from '../src/app/calls.ts';

test('positiveInt rejects blanks, non-integers, non-finite numbers, and zero or negative values', () => {
  assert.equal(positiveInt('', 5, 1, 10), 5);
  assert.equal(positiveInt('   ', 5, 1, 10), 5);
  assert.equal(positiveInt(null, 5, 1, 10), 5);
  assert.equal(positiveInt(undefined, 512, 16, 4096), 512);
  assert.equal(positiveInt(new File([], 'x.txt'), 5, 1, 10), 5);
  assert.equal(positiveInt(Number.NaN, 5, 1, 10), 5);
  assert.equal(positiveInt('NaN', 5, 1, 10), 5);
  assert.equal(positiveInt(Number.POSITIVE_INFINITY, 5, 1, 10), 5);
  assert.equal(positiveInt('Infinity', 5, 1, 10), 5);
  assert.equal(positiveInt('3.5', 5, 1, 10), 5);
  assert.equal(positiveInt(3.5, 5, 1, 10), 5);
  assert.equal(positiveInt('abc', 5, 1, 10), 5);
  assert.equal(positiveInt('0', 5, 1, 10), 5);
  assert.equal(positiveInt(0, 512, 16, 4096), 512);
  assert.equal(positiveInt('-4', 5, 1, 10), 5);
});

test('positiveInt parses valid positive integers and clamps to min and max', () => {
  assert.equal(positiveInt('7', 5, 1, 10), 7);
  assert.equal(positiveInt(' 8 ', 5, 1, 10), 8);
  assert.equal(positiveInt(12, 5, 1, 20), 12);
  assert.equal(positiveInt('4', 512, 16, 4096), 16);
  assert.equal(positiveInt('999', 5, 1, 10), 10);
  assert.equal(positiveInt(99999, 512, 16, 4096), 4096);
});

test('coerce validates bool, text, int, and date SQL parameters', () => {
  const param = (type: 'text' | 'int' | 'bool' | 'date', required = true) => ({ name: 'p', type, required });
  assert.deepEqual(coerce(param('bool'), 'on'), { value: true });
  assert.deepEqual(coerce(param('bool'), null), { value: false });
  assert.deepEqual(coerce(param('text'), '  '), { error: 'p is required.' });
  assert.deepEqual(coerce(param('text', false), '  '), { value: null });
  assert.deepEqual(coerce(param('text'), ' north '), { value: 'north' });
  assert.deepEqual(coerce(param('int'), ' -7 '), { value: -7 });
  assert.deepEqual(coerce(param('int', false), ''), { value: null });
  assert.deepEqual(coerce(param('int'), '2.5'), { error: 'p must be a whole number.' });
  assert.deepEqual(coerce(param('int'), '9007199254740993'), { error: 'p is too large.' });
  assert.deepEqual(coerce(param('date'), '2026-11-28'), { value: '2026-11-28' });
  assert.deepEqual(coerce(param('date'), '28-11-2026'), { error: 'p must be a date.' });
});

test('readParams applies prefix and returns first error or typed map', () => {
  const params = [
    { name: 'region', type: 'text' as const, required: true },
    { name: 'days', type: 'int' as const, required: false },
  ];
  const form = new FormData();
  form.set('a-region', ' west ');
  form.set('a-days', '14');
  assert.deepEqual(readParams(form, params, 'a-'), { params: { region: 'west', days: 14 } });

  form.set('a-days', '1.5');
  assert.deepEqual(readParams(form, params, 'a-'), { error: 'days must be a whole number.' });

  form.set('a-region', '');
  assert.deepEqual(readParams(form, params, 'a-'), { error: 'region is required.' });
});

test('readParams keeps an optional bool unset unless the user picks true or false', () => {
  const params = [
    { name: 'active', type: 'bool' as const, required: false },
    { name: 'strict', type: 'bool' as const, required: true },
  ];
  const form = new FormData();
  assert.deepEqual(readParams(form, params, 'b-'), { params: { active: null, strict: false } });
  form.set('b-active', '');
  assert.deepEqual(readParams(form, params, 'b-'), { params: { active: null, strict: false } });
  form.set('b-active', 'true');
  form.set('b-strict', 'on');
  assert.deepEqual(readParams(form, params, 'b-'), { params: { active: true, strict: true } });
  form.set('b-active', 'false');
  assert.deepEqual(readParams(form, params, 'b-'), { params: { active: false, strict: true } });
});

test('readParams treats prototype key names as plain own properties without polluting objects', () => {
  const protoKeys = ['__proto__', 'constructor', 'toString', 'valueOf', 'hasOwnProperty'];
  const params = protoKeys.map((name) => ({ name, type: 'string' as const, required: true }));
  const form = new FormData();
  for (const key of protoKeys) form.set(`p-${key}`, `val-${key}`);

  const parsed = readParams(form, params, 'p-');
  assert.ok('params' in parsed);
  for (const key of protoKeys) {
    assert.equal(Object.hasOwn(parsed.params, key), true, key);
    assert.equal(parsed.params[key], `val-${key}`, key);
  }
  assert.equal(Object.getPrototypeOf(parsed.params), Object.prototype);
  assert.equal(({} as Record<string, unknown>).hasOwnProperty, Object.prototype.hasOwnProperty);
});
