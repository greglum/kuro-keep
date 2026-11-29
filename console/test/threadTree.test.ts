import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { ThreadMessage } from '../src/lib/types.ts';
import { branchMessages, resolveBranch, shouldShowThreadStream } from '../src/app/threadTree.ts';

function msg(id: string, parent_id: string | null, seq: number): ThreadMessage {
  return {
    id,
    parent_id,
    seq,
    role: seq % 2 === 0 ? 'user' : 'assistant',
    content: `msg-${id}`,
    request_id: null,
    resource_id: seq % 2 === 0 ? null : 'm1',
    finish_reason: null,
    input_tokens: null,
    output_tokens: null,
    created_at: '2026-11-28T00:00:00Z',
  };
}

test('branchMessages returns empty for an empty message list', () => {
  assert.deepEqual(branchMessages([], null), []);
  assert.deepEqual(branchMessages([], 'missing'), []);
});

test('branchMessages walks linear and branched paths from leaf to root', () => {
  const m1 = msg('m1', null, 0);
  const m2 = msg('m2', 'm1', 1);
  const m3 = msg('m3', 'm2', 2);
  const m4 = msg('m4', 'm2', 3);
  const m5 = msg('m5', 'm4', 4);
  const all = [m1, m2, m3, m4, m5];

  assert.deepEqual(
    branchMessages(all, null).map((m) => m.id),
    ['m1', 'm2', 'm4', 'm5'],
  );
  assert.deepEqual(
    branchMessages(all, 'm3').map((m) => m.id),
    ['m1', 'm2', 'm3'],
  );
  assert.deepEqual(
    branchMessages(all, 'm2').map((m) => m.id),
    ['m1', 'm2'],
  );
});

test('branchMessages falls back to the latest message when leafId is missing', () => {
  const m1 = msg('m1', null, 0);
  const m2 = msg('m2', 'm1', 1);
  assert.deepEqual(
    branchMessages([m1, m2], 'stale-branch-id').map((m) => m.id),
    ['m1', 'm2'],
  );
  assert.deepEqual(
    branchMessages([m1, m2], '').map((m) => m.id),
    ['m1', 'm2'],
  );
});

test('branchMessages guards against parent cycles', () => {
  const a = msg('a', 'b', 0);
  const b = msg('b', 'a', 1);
  assert.deepEqual(
    branchMessages([a, b], 'b').map((m) => m.id),
    ['a', 'b'],
  );

  const self = msg('self', 'self', 0);
  assert.deepEqual(
    branchMessages([self], 'self').map((m) => m.id),
    ['self'],
  );
});

test('resolveBranch synchronizes missing leaf parentId with fallback branch', () => {
  assert.deepEqual(resolveBranch([], 'm1'), { messages: [], parentId: null });

  const m1 = msg('m1', null, 0);
  const m2 = msg('m2', 'm1', 1);
  const m3 = msg('m3', 'm2', 2);
  const m4 = msg('m4', 'm2', 3);

  const onBranch = resolveBranch([m1, m2, m3, m4], 'm3');
  assert.equal(onBranch.parentId, 'm3');
  assert.deepEqual(
    onBranch.messages.map((m) => m.id),
    ['m1', 'm2', 'm3'],
  );

  const missing = resolveBranch([m1, m2, m4], 'm3');
  assert.equal(missing.parentId, null);
  assert.deepEqual(
    missing.messages.map((m) => m.id),
    ['m1', 'm2', 'm4'],
  );
});

test('shouldShowThreadStream preserves unsaved reply for active thread and hides across thread switches', () => {
  assert.equal(shouldShowThreadStream('t1', 't1', 'done', 'not saved'), true);
  assert.equal(shouldShowThreadStream('t1', 't1', 'done', ''), true);
  assert.equal(shouldShowThreadStream('t1', 't1', 'idle', 'notice only'), true);
  assert.equal(shouldShowThreadStream('t1', 't1', 'idle', ''), false);
  assert.equal(shouldShowThreadStream('t1', 't2', 'done', 'not saved'), false);
});
