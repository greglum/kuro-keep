import { test } from 'node:test';
import assert from 'node:assert/strict';
import { baseUrlProblem, presetById } from '../src/management/connectionPresets.ts';

test('baseUrlProblem checks only the Vertex AI path shape', () => {
  const vertex = presetById('vertex_ai');
  assert.equal(
    baseUrlProblem(vertex, 'https://us-central1-aiplatform.googleapis.com/v1/projects/p-1/locations/us-central1/'),
    '',
  );
  assert.equal(baseUrlProblem(vertex, 'https://x/v1beta1/projects/p/locations/global'), '');
  for (const bad of ['https://x/v1', 'https://x/v2/projects/p/locations/l', 'https://x/v1/projects/P/locations/l', 'not a url'])
    assert.match(baseUrlProblem(vertex, bad), /must name a project and location/, bad);
  assert.equal(baseUrlProblem(presetById('openai'), 'https://x/v1'), '');
});
