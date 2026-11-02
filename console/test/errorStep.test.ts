import { test } from 'node:test';
import assert from 'node:assert/strict';
import { errorStep, STEP_TEXT } from '../src/components/errorStep.ts';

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

test('each next step reads as its own advice', () => {
  assert.match(STEP_TEXT['fresh-session'], /[Ss]ign/);
  assert.doesNotMatch(STEP_TEXT['fresh-session'], /operator|grant/, 'a session problem is not a missing grant');
  assert.match(STEP_TEXT['ask-for-grant'], /operator/);
  assert.match(STEP_TEXT['sign-in'], /[Ss]ign in/);
  assert.equal(new Set(Object.values(STEP_TEXT)).size, Object.keys(STEP_TEXT).length, 'no two steps share a sentence');
});
