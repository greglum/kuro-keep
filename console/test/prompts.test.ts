import assert from 'node:assert/strict';
import test from 'node:test';
import { buildPromptBody, buildRevisionBody, extractPlaceholders } from '../src/management/promptBody.ts';

test('extractPlaceholders deduplicates variables and catches malformed braces', () => {
  const ok = extractPlaceholders('Help {{ user }} with {{ topic }} about {{ user }}');
  assert.equal(ok.ok, true);
  if (ok.ok) assert.deepEqual(ok.names, ['user', 'topic']);

  assert.equal(extractPlaceholders('Broken {{ unclosed').ok, false);
  assert.equal(extractPlaceholders('Broken unmatched }}').ok, false);
  assert.equal(extractPlaceholders('Bad {{ 123bad }}').ok, false);
});

test('buildPromptBody and buildRevisionBody infer variables and validate model', () => {
  const built = buildPromptBody({
    id: 'support-triage',
    display_name: 'Support Triage',
    description: 'Routes tickets',
    app_id: 'helpdesk',
    tags: 'support, triage, support',
    system_template: 'Classify {{ area }}.',
    user_template: 'Question: {{ question }}',
    default_model: 'gpt-main',
    default_max_tokens: '512',
    defaults: { area: 'billing' },
  });
  assert.equal(built.ok, true);
  if (built.ok) {
    assert.deepEqual(built.body['tags'], ['support', 'triage']);
    assert.equal(built.body['default_model'], 'gpt-main');
    assert.equal(built.body['default_max_tokens'], 512);
    assert.deepEqual(built.body['variables'], [
      { name: 'area', required: false, default: 'billing' },
      { name: 'question', required: true },
    ]);
  }

  assert.equal(
    buildRevisionBody({
      system_template: '',
      user_template: '',
      default_model: '',
      default_max_tokens: '',
    }).ok,
    false,
  );
  assert.equal(
    buildRevisionBody({
      system_template: '',
      user_template: 'Hi',
      default_model: 'INVALID MODEL',
      default_max_tokens: '',
    }).ok,
    false,
  );
});
