import assert from 'node:assert/strict';
import test from 'node:test';
import {
  buildPromptPickerVariables,
  initialPromptVars,
  promptVarValue,
  setPromptVar,
} from '../src/app/promptPickerVars.ts';
import {
  buildPromptBody,
  buildRenderBody,
  buildRevisionBody,
  extractAllPlaceholders,
  extractPlaceholders,
  resolveRenderTarget,
} from '../src/management/promptBody.ts';
import type { PromptRevision } from '../src/lib/types.ts';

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

test('buildRevisionBody only applies own defaults for prototype-named placeholders', () => {
  const draft = {
    system_template: '{{ toString }} {{ __proto__ }}',
    user_template: '',
    default_model: '',
    default_max_tokens: '',
  };

  for (const input of [draft, { ...draft, defaults: {} }]) {
    const result = buildRevisionBody(input);
    assert.ok(result.ok);
    assert.deepEqual(result.body['variables'], [
      { name: 'toString', required: true },
      { name: '__proto__', required: true },
    ]);
  }

  const result = buildRevisionBody({
    ...draft,
    defaults: Object.fromEntries([['toString', 'plain'], ['__proto__', 'custom']]),
  });
  assert.ok(result.ok);
  assert.deepEqual(result.body['variables'], [
    { name: 'toString', required: false, default: 'plain' },
    { name: '__proto__', required: false, default: 'custom' },
  ]);
});

test('buildPromptPickerVariables omits blank required values and sends untouched defaults', () => {
  const variables = [{ name: 'topic', required: true }, { name: 'tone', required: true, default: 'formal' }];

  assert.deepEqual(buildPromptPickerVariables(variables, {}), { tone: 'formal' });
  assert.deepEqual(buildPromptPickerVariables(variables, { topic: '' }), { tone: 'formal' });
  const initial = initialPromptVars(variables);
  assert.deepEqual(buildPromptPickerVariables(variables, initial), { tone: 'formal' });
  assert.deepEqual(buildPromptPickerVariables(variables, setPromptVar(initial, 'tone', '')), {});
});

test('prompt picker ignores inherited variable values', () => {
  const variables = ['toString', 'valueOf', 'constructor', 'hasOwnProperty'].map((name) => ({ name, required: true }));

  for (const variable of variables) assert.equal(promptVarValue(variable, {}), '');
  assert.deepEqual(buildPromptPickerVariables(variables, {}), {});
});

test('prompt picker serializes __proto__ as an own variable without changing Object.prototype', () => {
  const variable = { name: '__proto__', required: true, default: 'initial' };
  const prototypeBefore = Object.getOwnPropertyDescriptors(Object.prototype);
  const initial = initialPromptVars([variable]);
  assert.ok(Object.hasOwn(initial, '__proto__'));
  assert.equal(promptVarValue(variable, initial), 'initial');

  const updated = setPromptVar(initial, '__proto__', 'chosen');
  assert.ok(Object.hasOwn(updated, '__proto__'));
  assert.equal(promptVarValue(variable, initial), 'initial');

  const payload = buildPromptPickerVariables([variable], updated);
  assert.ok(Object.hasOwn(payload, '__proto__'));
  assert.equal(JSON.stringify(payload), '{"__proto__":"chosen"}');
  assert.deepEqual(Object.getOwnPropertyDescriptors(Object.prototype), prototypeBefore);
});

test('load-and-publish round trip preserves required, default, and description declarations', () => {
  const loaded: PromptRevision = {
    version: 1,
    system_template: 'Write in a {{ tone }} style for {{ audience }}.',
    user_template: 'Summarize {{ topic }}.',
    default_model: 'nova-micro',
    default_max_tokens: 400,
    created_at: '2026-11-28T00:00:00Z',
    variables: [
      { name: 'tone', required: true, default: 'formal', description: 'Voice register' },
      { name: 'audience', required: false, default: '', description: 'Optional reader group' },
      { name: 'topic', required: true, description: 'Subject to summarize' },
      { name: 'unused_meta', required: false, default: 'keep-me' },
    ],
  };
  const basePlaceholders = extractAllPlaceholders(loaded.system_template, loaded.user_template);
  assert.equal(basePlaceholders.ok, true);

  const untouched = buildRevisionBody({
    system_template: loaded.system_template,
    user_template: loaded.user_template,
    default_model: loaded.default_model ?? '',
    default_max_tokens: String(loaded.default_max_tokens ?? ''),
    base_variables: loaded.variables,
    base_placeholders: basePlaceholders.ok ? basePlaceholders.names : [],
  });
  assert.equal(untouched.ok, true);
  if (untouched.ok) {
    assert.deepEqual(untouched.body['variables'], loaded.variables);
  }

  // Removing a placeholder drops that variable while preserving the rest and adding new placeholders.
  const edited = buildRevisionBody({
    system_template: 'Write in a {{ tone }} style.',
    user_template: 'Summarize {{ topic }} in {{ lang }}.',
    default_model: loaded.default_model ?? '',
    default_max_tokens: String(loaded.default_max_tokens ?? ''),
    base_variables: loaded.variables,
    base_placeholders: basePlaceholders.ok ? basePlaceholders.names : [],
  });
  assert.equal(edited.ok, true);
  if (edited.ok) {
    assert.deepEqual(edited.body['variables'], [
      { name: 'tone', required: true, default: 'formal', description: 'Voice register' },
      { name: 'topic', required: true, description: 'Subject to summarize' },
      { name: 'unused_meta', required: false, default: 'keep-me' },
      { name: 'lang', required: true },
    ]);
  }
});

test('resolveRenderTarget and buildRenderBody handle leading zeros and filter to declared variables', () => {
  const v2: PromptRevision = {
    version: 2,
    system_template: 'v2 {{ audience }}',
    user_template: 'u2 {{ topic }}',
    variables: [
      { name: 'audience', required: false, default: 'ops' },
      { name: 'topic', required: true },
    ],
    created_at: '2026-11-28T01:00:00Z',
  };
  const v1: PromptRevision = {
    version: 1,
    system_template: 'v1 {{ tone }}',
    user_template: '',
    variables: [{ name: 'tone', required: true, default: 'formal' }],
    created_at: '2026-11-28T00:00:00Z',
  };

  const t01 = resolveRenderTarget([v2, v1], ' 01 ');
  assert.equal(t01.invalid, false);
  assert.equal(t01.version, 1);
  assert.equal(t01.revision?.version, 1);

  const body = buildRenderBody(t01, { tone: 'casual', topic: 'stale-v2-val', audience: '' });
  assert.deepEqual(body, { version: 1, variables: { tone: 'casual' } });

  const blankTone = buildRenderBody(t01, { tone: '', topic: 'ignored' });
  assert.deepEqual(blankTone, { version: 1, variables: {} });

  // Blank version pins the concrete displayed revision version instead of null.
  const latest = resolveRenderTarget([v2, v1], '');
  assert.equal(latest.invalid, false);
  assert.equal(latest.version, 2);
  assert.equal(latest.revision?.version, 2);

  // Valid variable name __proto__ is serialized as an own property.
  const protoRev: PromptRevision = {
    version: 3,
    system_template: 'Use {{ __proto__ }}',
    user_template: '',
    variables: [{ name: '__proto__', required: true }],
    created_at: '2026-11-28T02:00:00Z',
  };
  const protoTarget = resolveRenderTarget([protoRev], '');
  const protoValues = Object.fromEntries([['__proto__', 'chosen']]);
  const protoBody = buildRenderBody(protoTarget, protoValues);
  assert.equal(JSON.stringify(protoBody), '{"version":3,"variables":{"__proto__":"chosen"}}');

  assert.equal(resolveRenderTarget([v2, v1], '0').invalid, true);
  assert.equal(resolveRenderTarget([v2, v1], 'abc').invalid, true);
});
