import { test } from 'node:test';
import assert from 'node:assert/strict';
import { errorStep } from '../src/components/errorStep.ts';

test('errorStep sends a repeated CSRF refusal to sign in, not to an operator', () => {
  const step = (kind: string, code = '', field = '') => errorStep({ kind, code, field } as Parameters<typeof errorStep>[0]);
  assert.equal(step('denied', 'csrf_failed'), 'fresh-session');
  assert.equal(step('denied', 'forbidden'), 'ask-for-grant');
  assert.equal(step('unauthenticated', 'unauthenticated'), 'sign-in');
  assert.equal(step('conflict', 'conflict'), 'reload');
  assert.equal(step('conflict', 'conflict', 'id'), null, 'a taken ID is not stale data');
  assert.equal(step('budget'), 'wait-for-allowance');
  assert.equal(step('unavailable'), 'retry');
  assert.equal(step('validation'), null);
});
