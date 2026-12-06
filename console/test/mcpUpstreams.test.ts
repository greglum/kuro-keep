import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  bulkApproveBody,
  isBulkEligible,
  MAX_BULK,
  pruneSelection,
  reviewOf,
  selectAll,
  selectedTools,
  type ReviewedRow,
} from '../src/management/mcpToolSelection.ts';

const NOW = '2026-01-02T00:00:00Z';
const row = (tool_name: string, over: Partial<ReviewedRow> = {}): ReviewedRow => ({
  tool_name,
  definition_sha256: `sha-${tool_name}`,
  upstream_updated_at: NOW,
  approved: false,
  removed_upstream: false,
  schema_supported: true,
  ...over,
});

test('only unapproved, listed, checkable tools of the current revision are eligible', () => {
  assert.equal(isBulkEligible(row('ok'), NOW), true);
  for (const over of [{ approved: true }, { removed_upstream: true }, { schema_supported: false }, { upstream_updated_at: 'older' }]) {
    assert.equal(isBulkEligible(row('no', over), NOW), false, JSON.stringify(over));
  }
});

test('the bulk body names each still eligible, unchanged selection once', () => {
  const a = row('a');
  const selection = selectAll([a, row('b'), row('c'), row('bad', { schema_supported: false })], NOW);
  assert.deepEqual([...selection.keys()], ['a', 'b', 'c']);
  // Since ticking: `a` is listed twice, `b` has a new definition, `c` can no longer be checked.
  const reloaded = [a, a, row('b', { definition_sha256: 'new' }), row('c', { schema_supported: false })];
  assert.deepEqual(bulkApproveBody(selectedTools(reloaded, selection, NOW), NOW), {
    expected_upstream_updated_at: NOW,
    tools: [{ tool_name: 'a', expected_sha256: 'sha-a' }],
  });
  const moved = row('a', { upstream_updated_at: 'later' });
  assert.deepEqual(selectedTools([moved], new Map([['a', reviewOf(a)]]), 'later'), []);
});

test('a selection is cut to the server cap', () => {
  const many = Array.from({ length: MAX_BULK + 1 }, (_, i) => row(`t${i}`));
  assert.equal(selectedTools(many, selectAll(many, NOW), NOW).length, MAX_BULK);
});

test('pruned ticks stay off if a tool later returns to an earlier hash', () => {
  const h1 = row('a', { definition_sha256: 'h1' });
  const h2 = row('a', { definition_sha256: 'h2' });
  let selection = selectAll([h1], NOW);
  assert.deepEqual(
    selectedTools([h1], selection, NOW).map((t) => t.tool_name),
    ['a'],
  );
  selection = pruneSelection([h2], selection, NOW);
  assert.deepEqual(selectedTools([h2], selection, NOW), []);
  assert.deepEqual(selectedTools([h1], selection, NOW), []);
});
