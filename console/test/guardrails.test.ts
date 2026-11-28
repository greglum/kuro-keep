import assert from 'node:assert/strict';
import test from 'node:test';
import { buildGuardrailBody, summarizeRules } from '../src/management/guardrailBody.ts';

test('buildGuardrailBody produces valid guardrail payload and hit limits', () => {
  const res = buildGuardrailBody({
    id: 'pii-redactor',
    display_name: 'PII Redactor',
    app_id: 'chat',
    stage: 'both',
    action: 'redact',
    priority: '50',
    piiKinds: ['ssn', 'credit_card'],
    promptInjection: true,
    regexName: 'ticket',
    regexPattern: 'TKT-\\d+',
    regexReplacement: '[TICKET]',
    enableHitLimit: true,
    maxHits: '3',
    windowMinutes: '60',
    lockMinutes: '30',
    lockMessage: 'Locked for repeated violations',
  });
  assert.equal(res.ok, true);
  if (res.ok) {
    assert.equal(res.body['app_id'], 'chat');
    assert.equal(res.body['priority'], 50);
    assert.deepEqual(res.body['hit_limit'], {
      max_hits: 3,
      window_minutes: 60,
      lock_minutes: 30,
      message: 'Locked for repeated violations',
    });
    assert.equal(
      summarizeRules([
        { kind: 'pii', kinds: ['ssn', 'email'] },
        { kind: 'prompt_injection' },
      ]),
      'PII (ssn, email) + Prompt injection',
    );
  }
});

test('buildGuardrailBody rejects bad id, bad regex, empty rules, and invalid limits', () => {
  const base = {
    id: 'valid-id',
    display_name: 'Valid Name',
    app_id: '',
    stage: 'input' as const,
    action: 'block' as const,
    priority: '100',
    piiKinds: [],
    promptInjection: true,
    regexName: '',
    regexPattern: '',
    regexReplacement: '',
    enableHitLimit: false,
    maxHits: '3',
    windowMinutes: '60',
    lockMinutes: '30',
    lockMessage: '',
  };
  assert.equal(buildGuardrailBody({ ...base, id: 'BAD_ID' }).ok, false);
  assert.equal(buildGuardrailBody({ ...base, promptInjection: false }).ok, false);
  assert.equal(buildGuardrailBody({ ...base, regexName: 'broken', regexPattern: '[unclosed' }).ok, false);
  assert.equal(buildGuardrailBody({ ...base, enableHitLimit: true, maxHits: '0' }).ok, false);
});
