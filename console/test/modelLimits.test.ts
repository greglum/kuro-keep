import { test } from 'node:test';
import assert from 'node:assert/strict';
import { clampTokens, decideMaxInputChars, exceedsInputChars, inputCharCount, modelLimits } from '../src/app/modelLimits.ts';
import type { AppResource } from '../src/lib/types.ts';

function model(capabilities?: AppResource['capabilities']): AppResource {
  return { id: 'm', kind: 'model', display_name: 'Model', operations: ['model.generate'], capabilities };
}

test('modelLimits uses server defaults of 1 to 1024 tokens and 32000 characters', () => {
  const defaults = { minTokens: 1, maxTokens: 1024, maxInputChars: 32000 };
  assert.deepEqual(modelLimits(undefined), defaults);
  assert.deepEqual(modelLimits(model()), defaults);
  assert.deepEqual(
    modelLimits(
      model({
        'model.generate': { options: { max_tokens: { minimum: 0, maximum: 1.5 } }, max_input_chars: -4 },
      }),
    ),
    defaults,
    'zero, fractional, and negative capability numbers are unusable',
  );
});

test('modelLimits reads a positive integer range from model.generate', () => {
  assert.deepEqual(
    modelLimits(
      model({
        'model.generate': {
          options: { max_tokens: { minimum: 1, maximum: 4096 } },
          max_input_chars: 8000,
        },
      }),
    ),
    { minTokens: 1, maxTokens: 4096, maxInputChars: 8000 },
  );
});

test('decideMaxInputChars defaults to 32000 when the decision limit is missing or unusable', () => {
  assert.equal(decideMaxInputChars(), 32_000);
  assert.equal(decideMaxInputChars(model()), 32_000);
  assert.equal(decideMaxInputChars(model({ 'model.generate': { max_input_chars: 8000 } })), 32_000);
  for (const limit of [undefined, 0, -4, 1.5, NaN]) {
    assert.equal(decideMaxInputChars(model({ 'model.decide': { max_input_chars: limit } })), 32_000);
  }
});

test('the decision limit counts Unicode scalars across input and context', () => {
  const limit = decideMaxInputChars(model({ 'model.decide': { max_input_chars: 4 } }));
  assert.equal(limit, 4);
  assert.equal(exceedsInputChars(['👍👍', '💡a'], limit), false);
  assert.equal(exceedsInputChars(['👍👍', '💡ab'], limit), true);
});

test('clampTokens caps 1025 at the default maximum, keeps it when the server allows 4096, and floors at 1', () => {
  const defaults = { minTokens: 1, maxTokens: 1024 };
  const wide = { minTokens: 1, maxTokens: 4096 };
  assert.equal(clampTokens(1025, defaults), 1024);
  assert.equal(clampTokens('1025', defaults), 1024);
  assert.equal(clampTokens(1025, wide), 1025);
  assert.equal(clampTokens(8, defaults), 8, 'a small count stays; the floor is 1, not 16');
  assert.equal(clampTokens(0, defaults), 1);
  assert.equal(clampTokens(-3, defaults), 1);
  assert.equal(clampTokens('', defaults), 512);
  assert.equal(clampTokens('   ', defaults), 512);
  assert.equal(clampTokens('nope', defaults), 512);
  assert.equal(clampTokens(null, defaults), 512);
  assert.equal(clampTokens(undefined, defaults), 512);
  assert.equal(clampTokens(1.5, defaults), 512);
});

test('exceedsInputChars counts Unicode scalars across system and prompt', () => {
  assert.equal(inputCharCount(['hi', '👍']), 3);
  const cap = 6;
  assert.equal(exceedsInputChars(['aaaa', 'bb'], cap), false);
  assert.equal(exceedsInputChars(['aaaa', 'bbb'], cap), true);
  assert.equal(exceedsInputChars(['👍👍', ''], cap), false);
  assert.equal(exceedsInputChars(['system', 'prompt text that overflows'], 32_000), false);
  const system = 's'.repeat(20_000);
  const prompt = 'p'.repeat(12_001);
  assert.equal(exceedsInputChars([system, prompt], 32_000), true);
});
