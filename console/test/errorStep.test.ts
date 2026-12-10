import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { ErrorKind } from '../src/lib/api.ts';
import {
  errorStep,
  errorTitle,
  focusAfterRetry,
  isAlert,
  showsMessage,
  STEP_TEXT,
  stepAction,
} from '../src/components/errorStep.ts';
import { busyActionError } from '../src/lib/loadState.ts';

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

test('stepAction offers a sign-in link, a retry button, or the sentence alone', () => {
  for (const step of ['sign-in', 'fresh-session'] as const) {
    for (const canRetry of [true, false]) {
      assert.deepEqual(stepAction(step, canRetry), { kind: 'sign-in', text: STEP_TEXT[step] }, `${step} links to sign in`);
    }
  }
  assert.deepEqual(stepAction('reload', true), { kind: 'button', label: 'Reload' });
  assert.deepEqual(stepAction('retry', true), { kind: 'button', label: 'Try again' });
  assert.deepEqual(stepAction('reload', false), { kind: 'text', text: STEP_TEXT.reload }, 'no button without a retry');
  assert.deepEqual(stepAction('retry', false), { kind: 'text', text: STEP_TEXT.retry });
  assert.deepEqual(stepAction('ask-for-grant', true), { kind: 'text', text: STEP_TEXT['ask-for-grant'] });
  assert.deepEqual(stepAction('wait-for-allowance', true), { kind: 'text', text: STEP_TEXT['wait-for-allowance'] });
  assert.equal(stepAction(null, true), null);
});

test('showsMessage hides the raw message only where the title or step says it', () => {
  const shows = (kind: string, code = '', field = '') =>
    showsMessage({ kind, code, field } as Parameters<typeof showsMessage>[0]);
  assert.equal(shows('denied', 'csrf_failed'), false, 'a repeated CSRF refusal reads as a session problem');
  assert.equal(shows('unauthenticated', 'unauthenticated'), false);
  assert.equal(shows('conflict', 'conflict', 'id'), false, 'a field conflict already shows its message as the title');
  assert.equal(shows('denied', 'forbidden'), true);
  assert.equal(shows('conflict', 'conflict'), true);
  assert.equal(shows('validation', 'invalid'), true);
  assert.equal(shows('unavailable'), true);
});

test('each next step reads as its own advice', () => {
  assert.match(STEP_TEXT['fresh-session'], /[Ss]ign/);
  assert.doesNotMatch(STEP_TEXT['fresh-session'], /operator|grant/, 'a session problem is not a missing grant');
  assert.match(STEP_TEXT['ask-for-grant'], /operator/);
  assert.match(STEP_TEXT['sign-in'], /[Ss]ign in/);
  assert.equal(new Set(Object.values(STEP_TEXT)).size, Object.keys(STEP_TEXT).length, 'no two steps share a sentence');
});

test('isAlert announces failures as alerts and leaves fixable input and stale data as warnings', () => {
  const alerts: Record<ErrorKind, boolean> = {
    unauthenticated: true,
    denied: true,
    validation: false,
    conflict: false,
    budget: true,
    not_found: true,
    unavailable: true,
  };
  for (const [kind, alert] of Object.entries(alerts)) {
    assert.equal(isAlert({ kind: kind as ErrorKind }), alert, kind);
  }
});

test('focusAfterRetry moves focus only when a retried load succeeds', () => {
  assert.equal(focusAfterRetry('ok', true), true);
  assert.equal(focusAfterRetry('ok', false), false, 'a first or background load leaves focus alone');
  assert.equal(focusAfterRetry('error', true), false, 'a failed retry leaves focus on its alert');
  assert.equal(focusAfterRetry('loading', true), false);
});

test('busyActionError gets its own notice title while staying an alert with retry guidance', () => {
  const err = busyActionError();
  assert.equal(errorTitle(err), 'Still working on the previous request');
  assert.equal(isAlert(err), true);
  assert.equal(showsMessage(err), true);
  const step = errorStep(err);
  assert.equal(step, 'retry');
  assert.deepEqual(stepAction(step, false), { kind: 'text', text: STEP_TEXT.retry });
});
