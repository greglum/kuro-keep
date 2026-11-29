/**
 * Prompt revision history table, restore-to-editor action, and accessible two-revision diff viewer.
 */
import { useMemo, useState } from 'preact/hooks';
import type { PromptRevision } from '../lib/types.ts';
import { Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import {
  collapseContext,
  diffRevisions,
  reconcileComparisonPair,
  type FieldDiff,
} from './promptDiff.ts';

const INITIAL_VISIBLE_ROWS = 200;

export interface PromptRevisionHistoryProps {
  promptId: string;
  currentVersion: number;
  revisions: PromptRevision[];
  onLoadRevision: (rev: PromptRevision) => void;
}

function TemplateDiff({
  label,
  diff,
  pairKey,
}: {
  label: string;
  diff: FieldDiff;
  pairKey: string;
}) {
  const [expandedKey, setExpandedKey] = useState<string | null>(null);
  const items = useMemo(() => (diff.unchanged ? [] : collapseContext(diff.lines)), [diff]);
  const showAll = expandedKey === pairKey;
  const visible = showAll ? items : items.slice(0, INITIAL_VISIBLE_ROWS);
  const hiddenCount = items.length - visible.length;
  const summary = diff.unchanged ? 'No changes' : `+${diff.added} / -${diff.removed} lines`;

  return (
    <div class="group">
      <h4>
        {label} <span class="small dim">({summary})</span>
      </h4>
      {diff.unchanged ? (
        <p class="small dim">Identical in both revisions.</p>
      ) : (
        <>
          {diff.truncated && (
            <p class="small">Large edit detected; showing block diff instead of line-aligned diff.</p>
          )}
          <div class="diff-view" role="region" aria-label={`${label} diff`}>
            <ol class="diff-lines">
              {visible.map((item, idx) => {
                if (item.kind === 'skipped') {
                  return (
                    <li key={`skip-${idx}`} class="diff-line diff-line-skipped">
                      <span class="diff-num" aria-hidden="true">
                        ...
                      </span>
                      <span class="diff-num" aria-hidden="true">
                        ...
                      </span>
                      <span class="diff-mark" aria-hidden="true" />
                      <span class="diff-text">{item.count} unchanged lines hidden</span>
                    </li>
                  );
                }
                const { line } = item;
                const marker = line.kind === 'added' ? '+' : line.kind === 'removed' ? '-' : ' ';
                const srPrefix = line.kind === 'added' ? 'Added: ' : line.kind === 'removed' ? 'Removed: ' : '';
                return (
                  <li key={idx} class={`diff-line diff-line-${line.kind}`}>
                    <span class="diff-num" aria-hidden="true">
                      {line.baseLine ?? ''}
                    </span>
                    <span class="diff-num" aria-hidden="true">
                      {line.compareLine ?? ''}
                    </span>
                    <span class="diff-mark" aria-hidden="true">
                      {marker}
                    </span>
                    <code class="diff-text">
                      {srPrefix && <span class="visually-hidden">{srPrefix}</span>}
                      {line.text === '' ? ' ' : line.text}
                    </code>
                  </li>
                );
              })}
            </ol>
          </div>
          {hiddenCount > 0 && (
            <div class="form-actions">
              <button type="button" class="button button-small" onClick={() => setExpandedKey(pairKey)}>
                Show remaining {hiddenCount} diff rows ({label})
              </button>
            </div>
          )}
        </>
      )}
    </div>
  );
}

export function PromptRevisionHistory({
  promptId,
  currentVersion,
  revisions,
  onLoadRevision,
}: PromptRevisionHistoryProps) {
  const [selection, setSelection] = useState<{ promptId: string; pair: [number, number] } | null>(null);

  const sorted = useMemo(() => revisions.toSorted((a, b) => b.version - a.version), [revisions]);
  const currentPair = selection && selection.promptId === promptId ? selection.pair : null;
  const effectivePair = useMemo(() => reconcileComparisonPair(sorted, currentPair), [sorted, currentPair]);
  const baseRev = effectivePair ? sorted.find((r) => r.version === effectivePair[0]) : undefined;
  const compareRev = effectivePair ? sorted.find((r) => r.version === effectivePair[1]) : undefined;
  const diff = useMemo(
    () => (baseRev && compareRev && baseRev.version !== compareRev.version ? diffRevisions(baseRev, compareRev) : null),
    [baseRev, compareRev],
  );

  if (sorted.length === 0) return null;

  const pairKey = effectivePair ? `${promptId}:${effectivePair[0]}:${effectivePair[1]}` : '';

  return (
    <div class="group">
      <h3>Revision history</h3>
      <DataTable
        label={`Revisions for ${promptId}`}
        rows={sorted}
        rowKey={(r) => String(r.version)}
        columns={[
          {
            label: 'Version',
            head: true,
            cell: (r) => (
              <>
                <code>v{r.version}</code>
                {r.version === currentVersion && (
                  <>
                    {' '}
                    <span class="badge badge-ok">Latest</span>
                  </>
                )}
              </>
            ),
          },
          { label: 'Published', cell: (r) => <Time value={r.created_at} /> },
          {
            label: 'Variables',
            wrap: true,
            cell: (r) =>
              r.variables.length ? r.variables.map((v) => v.name).join(', ') : <span class="dim">None</span>,
          },
          { label: 'Default model', cell: (r) => r.default_model ?? <span class="dim">Caller</span> },
          {
            label: 'Max tokens',
            cell: (r) => (r.default_max_tokens != null ? String(r.default_max_tokens) : <span class="dim">Caller</span>),
          },
          {
            label: 'Actions',
            actions: true,
            hiddenLabel: true,
            cell: (r) => (
              <button type="button" class="button button-small" onClick={() => onLoadRevision(r)}>
                Load into editor
                <span class="visually-hidden"> version v{r.version}</span>
              </button>
            ),
          },
        ]}
      />

      {effectivePair && sorted.length >= 2 && (
        <div class="group diff-section">
          <h3>Compare revisions</h3>
          <div class="form-grid diff-controls">
            <label class="field">
              <span>Base revision</span>
              <select
                value={String(effectivePair[0])}
                onChange={(e) => {
                  const nextBase = Number(e.currentTarget.value);
                  if (Number.isFinite(nextBase)) setSelection({ promptId, pair: [nextBase, effectivePair[1]] });
                }}
              >
                {sorted.map((r) => (
                  <option key={r.version} value={String(r.version)}>
                    v{r.version}
                    {r.version === currentVersion ? ' (latest)' : ''}
                  </option>
                ))}
              </select>
            </label>
            <label class="field">
              <span>Compare revision</span>
              <select
                value={String(effectivePair[1])}
                onChange={(e) => {
                  const nextCompare = Number(e.currentTarget.value);
                  if (Number.isFinite(nextCompare)) setSelection({ promptId, pair: [effectivePair[0], nextCompare] });
                }}
              >
                {sorted.map((r) => (
                  <option key={r.version} value={String(r.version)}>
                    v{r.version}
                    {r.version === currentVersion ? ' (latest)' : ''}
                  </option>
                ))}
              </select>
            </label>
          </div>

          {effectivePair[0] === effectivePair[1] ? (
            <p class="small">Select two different revisions to compare.</p>
          ) : diff && !diff.hasChanges ? (
            <p class="small">
              Revisions <code>v{diff.baseVersion}</code> and <code>v{diff.compareVersion}</code> are identical.
            </p>
          ) : (
            diff && (
              <>
                {diff.metadata.length > 0 && (
                  <div class="group">
                    <h4>Metadata changes</h4>
                    <dl class="facts">
                      {diff.metadata.map((m) => (
                        <div key={m.field}>
                          <dt>{m.field}</dt>
                          <dd>
                            <code>{m.from}</code> to <code>{m.to}</code>
                          </dd>
                        </div>
                      ))}
                    </dl>
                  </div>
                )}
                <TemplateDiff label="System template" diff={diff.system} pairKey={`${pairKey}:sys`} />
                <TemplateDiff label="User template" diff={diff.user} pairKey={`${pairKey}:usr`} />
              </>
            )
          )}
        </div>
      )}
    </div>
  );
}
