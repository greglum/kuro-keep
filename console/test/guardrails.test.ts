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

const base = {
  id: 'valid-id',
  display_name: 'Valid Name',
  app_id: '',
  stage: 'input' as const,
  action: 'block' as const,
  priority: '100',
  piiKinds: [],
  promptInjection: false,
  regexName: '',
  regexPattern: '',
  regexReplacement: '',
  enableHitLimit: false,
  maxHits: '3',
  windowMinutes: '60',
  lockMinutes: '30',
  lockMessage: '',
};

test('buildGuardrailBody accepts Rust regex flags and a 512-character Unicode pattern', () => {
  for (const pattern of ['(?i)secret', '(?m)^internal-', '(?s)a.b', '😀'.repeat(512)]) {
    const res = buildGuardrailBody({
      ...base,
      action: 'redact',
      regexName: 'redactor',
      regexPattern: pattern,
      regexReplacement: '[REDACTED]',
    });
    assert.ok(res.ok, `Expected the pattern to be accepted: ${pattern}`);
    assert.deepEqual(res.body['rules'], [
      { kind: 'regex', name: 'redactor', pattern, replacement: '[REDACTED]' },
    ]);
  }
});

test('buildGuardrailBody rejects bad IDs, empty rules, and invalid hit limits', () => {
  assert.equal(buildGuardrailBody({ ...base, id: 'BAD_ID', promptInjection: true }).ok, false);
  assert.equal(buildGuardrailBody(base).ok, false);
  const limited = { ...base, promptInjection: true, enableHitLimit: true };
  assert.equal(buildGuardrailBody({ ...limited, maxHits: '0' }).ok, false);
  assert.equal(buildGuardrailBody({ ...limited, windowMinutes: '0' }).ok, false);
  assert.equal(buildGuardrailBody({ ...limited, lockMinutes: '0' }).ok, false);
});

test('buildGuardrailBody rejects controls in regex names or replacements and patterns over 512 characters', () => {
  const regex = { ...base, regexPattern: 'secret' };
  assert.equal(buildGuardrailBody({ ...regex, regexName: 'bad\nname' }).ok, false);
  assert.equal(buildGuardrailBody({ ...regex, regexReplacement: 'bad\ntext' }).ok, false);
  assert.equal(buildGuardrailBody({ ...regex, regexPattern: '😀'.repeat(513) }).ok, false);
});
