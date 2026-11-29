/**
 * Try one named operation: `POST /admin/resources/{id}/dry-run` (docs/SQL.md), with `config`
 * holding the settings in the revision form. Nothing is saved, at most 20 rows come back, and the
 * run is audited by operation and parameter names only. Values render as text.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import { ActionStatus, Empty, useFieldFeedback } from '../components/State.tsx';
import { DataTable, type Column } from '../components/Table.tsx';
import { SqlParamFields, sqlParamField, type ParamField } from '../app/SqlPanel.tsx';
import { readParams } from '../app/calls.ts';
import { ENGINES, type Engine } from './sqlConfig.ts';
import { SubmitButton } from '../components/Controls.tsx';

export interface TryOperation {
  /** Stable while the operation is edited, so a rename keeps the selection. */
  key: string;
  name: string;
  description?: string;
  params: ParamField[];
}

interface DryRunResult {
  operation: string;
  engine: Engine;
  revision: number | null;
  columns: string[];
  rows: unknown[][];
  truncated: boolean;
  elapsed_ms: number;
}

/** A cell as text: null stays visible, JSON values are written out. */
const cellText = (v: unknown) => (v == null ? null : typeof v === 'object' ? JSON.stringify(v) : String(v));

function ResultTable({ result }: { result: DryRunResult }) {
  if (result.rows.length === 0)
    return (
      <Empty>
        <p>The operation ran and returned no rows.</p>
      </Empty>
    );
  const columns: Column<unknown[]>[] = result.columns.map((name, j) => ({
    key: String(j),
    label: name,
    cell: (row) => {
      const t = cellText(row[j]);
      return t == null ? <span class="dim">null</span> : t;
    },
  }));
  return <DataTable label={`Dry run of ${result.operation}`} rows={result.rows} columns={columns} rowKey={(_, i) => String(i)} />;
}

export function SqlDryRun({
  resourceId,
  idBase,
  operations,
  selected,
  onSelect,
  proposed,
}: {
  resourceId: string;
  idBase: string;
  operations: TryOperation[];
  /** The operation picked here or by the form's per-operation Try it buttons. */
  selected?: string;
  onSelect: (key: string) => void;
  /** The settings in the form, or why they cannot run yet. */
  proposed: () => { config: Record<string, unknown> } | { problem: string };
}) {
  const op = operations.find((o) => o.key === selected) ?? operations[0];
  const [problem, setProblem] = useState('');
  const [state, run, reset] = useAction((body: Record<string, unknown>) =>
    request<DryRunResult>(`/admin/resources/${encodeURIComponent(resourceId)}/dry-run`, { method: 'POST', body }),
  );
  const fields = useFieldFeedback(state);
  if (!op)
    return (
      <Empty>
        <p>No operations to try.</p>
      </Empty>
    );
  const choose = (k: string) => {
    reset();
    setProblem('');
    onSelect(k);
  };
  const submit = (form: HTMLFormElement) => {
    const r = readParams(new FormData(form), op.params, 'dry-');
    if ('error' in r) return setProblem(r.error);
    const p = proposed();
    if ('problem' in p) return setProblem(p.problem);
    setProblem('');
    void run({ operation: op.name, params: r.params, config: p.config });
  };
  return (
    <form
      class="form sql-try"
      aria-describedby={`${idBase}-note`}
      onSubmit={(e) => {
        e.preventDefault();
        submit(e.currentTarget);
      }}
    >
      <p id={`${idBase}-note`} class="small">
        Runs the settings in the form above, not the saved revision. Nothing is saved; at most 20 rows come back.
      </p>
      <label class="field">
        <span>Operation</span>
        <select id={`${idBase}-op`} value={op.key} onChange={(e) => choose(e.currentTarget.value)}>
          {operations.map((o) => (
            <option key={o.key} value={o.key}>
              {o.name || '(unnamed)'}
            </option>
          ))}
        </select>
        {op.description && <small>{op.description}</small>}
      </label>
      <SqlParamFields params={op.params} prefix="dry-" idBase={`${idBase}-p`} keyBase={op.key} fields={fields} />
      {problem && (
        <p class="field-error" role="alert">
          {problem}
        </p>
      )}
      <div class="form-actions">
        <SubmitButton busy={state.status === 'pending'} class="button" disabled={!op.name}>
          {state.status === 'pending' ? 'Running…' : 'Run dry run'}
        </SubmitButton>
      </div>
      <ActionStatus
        state={state} inline={op.params.map((p) => sqlParamField(p.name))}
        pending="Running"
        announce={(r) =>
          `${r.rows.length} ${r.rows.length === 1 ? 'row' : 'rows'} in ${r.elapsed_ms} ms${r.truncated ? ', truncated' : ''}`
        }
        success={(r) => (
          <>
            <p class="result-count">
              {r.revision == null ? 'Unsaved settings' : `Revision ${r.revision}`} on {ENGINES[r.engine]?.label ?? r.engine} ·{' '}
              {r.rows.length} {r.rows.length === 1 ? 'row' : 'rows'} · {r.elapsed_ms} ms
            </p>
            <ResultTable result={r} />
            {r.truncated && <p class="small">Truncated: the result reached the 20-row dry-run limit or a size limit.</p>}
          </>
        )}
      />
    </form>
  );
}
