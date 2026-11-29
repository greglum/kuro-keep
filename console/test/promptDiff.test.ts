import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import {
  collapseContext,
  defaultComparisonPair,
  diffLines,
  diffRevisions,
  reconcileComparisonPair,
} from '../src/management/promptDiff.ts';
import type { PromptRevision } from '../src/lib/types.ts';

function rev(partial: Partial<PromptRevision> & { version: number }): PromptRevision {
  return {
    version: partial.version,
    system_template: partial.system_template ?? '',
    user_template: partial.user_template ?? '',
    variables: partial.variables ?? [],
    default_model: partial.default_model ?? null,
    default_max_tokens: partial.default_max_tokens ?? null,
    created_at: partial.created_at ?? '2026-11-28T00:00:00Z',
  };
}

describe('promptDiff', () => {
  it('detects identical strings and empty templates cleanly', () => {
    const empty = diffLines('', '');
    assert.equal(empty.unchanged, true);
    assert.deepEqual(empty.lines, []);

    const same = diffLines('line 1\nline 2', 'line 1\nline 2');
    assert.equal(same.unchanged, true);
    assert.equal(same.added, 0);
    assert.equal(same.removed, 0);
    assert.equal(same.lines.length, 2);
  });

  it('computes line-level additions, removals, and line numbers', () => {
    const d = diffLines('alpha\nbeta\ngamma', 'alpha\nBETA\ngamma\ndelta');
    assert.equal(d.unchanged, false);
    assert.equal(d.truncated, false);
    assert.equal(d.added, 2);
    assert.equal(d.removed, 1);
    assert.deepEqual(
      d.lines.map((l) => [l.kind, l.text, l.baseLine, l.compareLine]),
      [
        ['equal', 'alpha', 1, 1],
        ['removed', 'beta', 2, null],
        ['added', 'BETA', null, 2],
        ['equal', 'gamma', 3, 3],
        ['added', 'delta', null, 4],
      ],
    );
  });

  it('falls back to a bounded block diff when middle exceeds maxCells', () => {
    const base = 'same\nold1\nold2\nold3\ntail';
    const next = 'same\nnew1\nnew2\nnew3\ntail';
    const d = diffLines(base, next, 4);
    assert.equal(d.truncated, true);
    assert.equal(d.removed, 3);
    assert.equal(d.added, 3);
    assert.equal(d.lines[0].kind, 'equal');
    assert.equal(d.lines[d.lines.length - 1].kind, 'equal');
  });

  it('compares templates and metadata while ignoring variable ordering alone', () => {
    const v1 = rev({
      version: 1,
      system_template: 'You are concise.',
      user_template: 'Summarize {{topic}} for {{audience}}.',
      default_model: 'nova-micro',
      default_max_tokens: 256,
      variables: [
        { name: 'topic', required: true },
        { name: 'audience', required: false, default: 'engineers' },
      ],
    });
    const v2 = rev({
      version: 2,
      system_template: 'You are concise.\nCite facts.',
      user_template: 'Summarize {{topic}} for {{audience}}.',
      default_model: 'nova-lite',
      default_max_tokens: 512,
      variables: [
        { name: 'audience', required: false, default: 'engineers' },
        { name: 'topic', required: true },
      ],
    });
    const diff = diffRevisions(v1, v2);
    assert.equal(diff.hasChanges, true);
    assert.equal(diff.system.added, 1);
    assert.equal(diff.user.unchanged, true);
    assert.deepEqual(diff.metadata, [
      { field: 'Default model', from: 'nova-micro', to: 'nova-lite' },
      { field: 'Default max tokens', from: '256', to: '512' },
    ]);
  });

  it('detects required-variable default changes and description-only changes', () => {
    const base = rev({
      version: 1,
      system_template: 'Write in {{ tone }} style.',
      variables: [{ name: 'tone', required: true, default: 'formal', description: 'Voice' }],
    });
    const changedDefault = rev({
      version: 2,
      system_template: 'Write in {{ tone }} style.',
      variables: [{ name: 'tone', required: true, default: 'casual', description: 'Voice' }],
    });
    const diffDefault = diffRevisions(base, changedDefault);
    assert.equal(diffDefault.hasChanges, true);
    assert.equal(diffDefault.metadata.length, 1);
    assert.equal(diffDefault.metadata[0]?.field, 'Variables');
    assert.match(diffDefault.metadata[0]?.from ?? '', /"formal"/);
    assert.match(diffDefault.metadata[0]?.to ?? '', /"casual"/);

    const changedDesc = rev({
      version: 3,
      system_template: 'Write in {{ tone }} style.',
      variables: [{ name: 'tone', required: true, default: 'formal', description: 'Updated voice' }],
    });
    const diffDesc = diffRevisions(base, changedDesc);
    assert.equal(diffDesc.hasChanges, true);
    assert.equal(diffDesc.metadata.length, 1);
    assert.match(diffDesc.metadata[0]?.to ?? '', /Updated voice/);
  });

  it('collapses long unchanged context runs around edits', () => {
    const base = Array.from({ length: 30 }, (_, i) => `line ${i + 1}`).join('\n');
    const next = Array.from({ length: 30 }, (_, i) => (i === 15 ? 'LINE 16 EDITED' : `line ${i + 1}`)).join('\n');
    const d = diffLines(base, next);
    const collapsed = collapseContext(d.lines, 2);
    const skipped = collapsed.filter((x) => x.kind === 'skipped');
    assert.equal(skipped.length, 2);
    assert.ok(collapsed.length < 10, `expected compact collapsed diff, got ${collapsed.length}`);
  });

  it('reconciles default and stale revision comparison selections', () => {
    const revs = [rev({ version: 3 }), rev({ version: 2 }), rev({ version: 1 })];
    assert.deepEqual(defaultComparisonPair(revs), [2, 3]);
    assert.equal(defaultComparisonPair([rev({ version: 1 })]), null);
    assert.deepEqual(reconcileComparisonPair(revs, [1, 3]), [1, 3]);
    assert.deepEqual(reconcileComparisonPair(revs, [1, 9]), [2, 3]);
  });
});
