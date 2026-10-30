import { useState } from 'preact/hooks';
import { useAction } from '../lib/hooks.ts';
import type { AppResource, SqlOperation, SqlParam, SqlResult } from '../lib/types.ts';
import { ActionStatus, Empty } from '../components/State.tsx';
import { coerce, runSql, type ParamValue } from './calls.ts';

export interface SqlChoice {
  resource: string;
  op: SqlOperation;
}

export function sqlChoices(resources: AppResource[]): SqlChoice[] {
  return resources
    .filter((r) => r.kind === 'sql' && r.operations.includes('sql.query'))
    .flatMap((r) => (r.sql_operations ?? []).map((op) => ({ resource: r.id, op })));
}

const choiceKey = (c: SqlChoice) => `${c.resource}/${c.op.name}`;

/** Read typed parameters from a form. Returns the first error or the values. */
export function readParams(
  form: FormData,
  params: SqlParam[],
  prefix: string,
): { params: Record<string, ParamValue> } | { error: string } {
  const out: Record<string, ParamValue> = {};
  for (const p of params) {
    const r = coerce(p, form.get(`${prefix}${p.name}`));
    if ('error' in r) return r;
    out[p.name] = r.value;
  }
  return { params: out };
}

export function SqlChoiceFields({
  choices,
  value,
  onChange,
  prefix,
  idBase,
}: {
  choices: SqlChoice[];
  value: SqlChoice;
  onChange: (c: SqlChoice) => void;
  prefix: string;
  idBase: string;
}) {
  return (
    <>
      <label class="field">
        <span>Operation</span>
        <select
          value={choiceKey(value)}
          onChange={(e) => {
            const next = choices.find((c) => choiceKey(c) === e.currentTarget.value);
            if (next) onChange(next);
          }}
        >
          {choices.map((c) => (
            <option key={choiceKey(c)} value={choiceKey(c)}>
              {c.op.name} ({c.resource})
            </option>
          ))}
        </select>
        {value.op.description && <small>{value.op.description}</small>}
      </label>
      <SqlParamFields params={value.op.params} prefix={prefix} idBase={idBase} keyBase={choiceKey(value)} />
    </>
  );
}

/** A parameter with the bounds an operator set; app mode sees only name, type and required. */
export type ParamField = SqlParam & { max_len?: number; min?: number; max?: number };

/** Typed inputs for an operation's parameters, named `${prefix}${name}` for readParams. */
export function SqlParamFields({
  params,
  prefix,
  idBase,
  keyBase,
}: {
  params: ParamField[];
  prefix: string;
  idBase: string;
  keyBase: string;
}) {
  return (
    <>
      {params.map((p) => (
        <label class={p.type === 'bool' ? 'check' : 'field'} key={`${keyBase}-${p.name}`}>
          {p.type === 'bool' ? (
            <>
              <input type="checkbox" name={`${prefix}${p.name}`} id={`${idBase}-${p.name}`} /> {p.name}
            </>
          ) : (
            <>
              <span>
                {p.name}{' '}
                <span class="dim">
                  ({p.type}
                  {p.required ? ', required' : ''})
                </span>
              </span>
              {p.type === 'int' ? (
                <input
                  name={`${prefix}${p.name}`}
                  type="number"
                  step={1}
                  min={p.min}
                  max={p.max}
                  required={p.required}
                  autocomplete="off"
                />
              ) : p.type === 'date' ? (
                <input name={`${prefix}${p.name}`} type="date" required={p.required} />
              ) : (
                <input name={`${prefix}${p.name}`} type="text" maxLength={p.max_len} required={p.required} autocomplete="off" />
              )}
            </>
          )}
        </label>
      ))}
    </>
  );
}

export function SqlTable({ result, caption }: { result: SqlResult; caption: string }) {
  if (result.rows.length === 0)
    return (
      <Empty>
        <p>The operation ran and returned no rows.</p>
      </Empty>
    );
  return (
    <>
      <p class="result-count">
        {result.rows.length} {result.rows.length === 1 ? 'row' : 'rows'}
        {result.truncated ? ', truncated' : ''}
      </p>
      <div class="table-wrap table-scroll" role="region" aria-label={`${caption} table`} tabIndex={0}>
        <table>
          <caption class="visually-hidden">{caption}</caption>
          <thead>
            <tr>
              {result.columns.map((c) => (
                <th scope="col" key={c}>
                  {c}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {result.rows.map((row, i) => (
              <tr key={i}>
                {row.map((cell, j) => (
                  <td key={j}>{cell == null ? <span class="dim">null</span> : String(cell)}</td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {result.truncated && <p class="small">Truncated: the result reached the operation’s row or size limit.</p>}
    </>
  );
}

export function SqlPanel({ resources }: { resources: AppResource[] }) {
  const choices = sqlChoices(resources);
  const [choice, setChoice] = useState<SqlChoice | null>(choices[0] ?? null);
  const [problem, setProblem] = useState('');
  const [state, run] = useAction((c: SqlChoice, params: Record<string, ParamValue>) => runSql(c.resource, c.op.name, params));
  if (!choice)
    return (
      <Empty>
        <p>No SQL operations are granted to you through this app.</p>
      </Empty>
    );
  return (
    <>
      <h2>Run a SQL operation</h2>
      <p class="small">An operator writes and approves each operation. Pick one and fill in its parameters.</p>
      <form
        class="form"
        onSubmit={(e) => {
          e.preventDefault();
          const r = readParams(new FormData(e.currentTarget), choice.op.params, 'p-');
          if ('error' in r) {
            setProblem(r.error);
            return;
          }
          setProblem('');
          void run(choice, r.params);
        }}
      >
        <SqlChoiceFields choices={choices} value={choice} onChange={setChoice} prefix="p-" idBase="sql" />
        {problem && (
          <p class="field-error" role="alert">
            {problem}
          </p>
        )}
        <div class="form-actions">
          <button class="button button-primary" type="submit" disabled={state.status === 'pending'}>
            {state.status === 'pending' ? 'Running…' : 'Run'}
          </button>
        </div>
      </form>
      <ActionStatus
        state={state}
        pending="Running"
        announce={(r) => `${r.rows.length} ${r.rows.length === 1 ? 'row' : 'rows'}${r.truncated ? ', more not shown' : ''}`}
        success={(r) => <SqlTable result={r} caption={`Result of ${choice.op.name}`} />}
      />
    </>
  );
}
