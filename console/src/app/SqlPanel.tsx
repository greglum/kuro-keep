import { useState } from 'preact/hooks';
import { useAction } from '../lib/hooks.ts';
import type { AppResource, SqlOperation, SqlParam, SqlResult } from '../lib/types.ts';
import { ActionStatus, Empty, useFieldFeedback } from '../components/State.tsx';
import { readParams, runSql, type ParamValue } from './calls.ts';
import { SubmitButton } from '../components/Controls.tsx';
import { TableRegion } from '../components/Table.tsx';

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

export function SqlChoiceFields({
  choices,
  value,
  onChange,
  prefix,
  idBase,
  fields,
}: {
  choices: SqlChoice[];
  value: SqlChoice;
  onChange: (c: SqlChoice) => void;
  prefix: string;
  idBase: string;
  fields?: ReturnType<typeof useFieldFeedback>;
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
      <SqlParamFields params={value.op.params} prefix={prefix} idBase={idBase} keyBase={choiceKey(value)} {...(fields ? { fields } : {})} />
    </>
  );
}

/** A parameter with the bounds an operator set; app mode sees only name, type and required. */
export type ParamField = SqlParam & { max_len?: number; min?: number; max?: number };

export function sqlParamField(name: string): string {
  return `/params/${name.replaceAll('~', '~0').replaceAll('/', '~1')}`;
}

/** Typed inputs for an operation's parameters, named `${prefix}${name}` for readParams. */
export function SqlParamFields({
  params,
  prefix,
  idBase,
  keyBase,
  fields,
}: {
  params: ParamField[];
  prefix: string;
  idBase: string;
  keyBase: string;
  fields?: ReturnType<typeof useFieldFeedback>;
}) {
  return (
    <>
      {params.map((p) => {
        const field = sqlParamField(p.name);
        const feedback = fields?.props(field);
        return (
          <label class={p.type === 'bool' && p.required ? 'check' : 'field'} key={`${keyBase}-${p.name}`}>
            {p.type === 'bool' && p.required ? (
              <>
                <input type="checkbox" name={`${prefix}${p.name}`} id={`${idBase}-${p.name}`} {...feedback} /> {p.name}
              </>
            ) : p.type === 'bool' ? (
              <>
                <span>
                  {p.name} <span class="dim">(bool)</span>
                </span>
                <select name={`${prefix}${p.name}`} id={`${idBase}-${p.name}`} {...feedback}>
                  <option value="">Not set</option>
                  <option value="true">True</option>
                  <option value="false">False</option>
                </select>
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
                    {...feedback}
                  />
                ) : p.type === 'date' ? (
                  <input name={`${prefix}${p.name}`} type="date" required={p.required} {...feedback} />
                ) : (
                  <input name={`${prefix}${p.name}`} type="text" maxLength={p.max_len} required={p.required} autocomplete="off" {...feedback} />
                )}
              </>
            )}
            {fields?.error(field)}
          </label>
        );
      })}
    </>
  );
}

export function formatCell(cell: unknown): string {
  if (cell == null) return '';
  return typeof cell === 'object' ? JSON.stringify(cell) : String(cell);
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
      <TableRegion class="table-scroll" label={`${caption} table`}>
        <table>
          <caption class="visually-hidden">{caption}</caption>
          <thead>
            <tr>
              {result.columns.map((c, i) => (
                <th scope="col" key={`${i}:${c}`}>
                  {c}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {result.rows.map((row, i) => (
              <tr key={i}>
                {row.map((cell, j) => (
                  <td key={j}>{cell == null ? <span class="dim">null</span> : formatCell(cell)}</td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </TableRegion>
      {result.truncated && <p class="small">Truncated: the result reached the operation’s row or size limit.</p>}
    </>
  );
}

export function SqlPanel({ resources }: { resources: AppResource[] }) {
  const choices = sqlChoices(resources);
  const [choice, setChoice] = useState<SqlChoice | null>(choices[0] ?? null);
  const activeChoice = choice
    ? (choices.find((c) => choiceKey(c) === choiceKey(choice)) ?? choices[0] ?? null)
    : (choices[0] ?? null);
  const [problem, setProblem] = useState('');
  const [state, run] = useAction((c: SqlChoice, params: Record<string, ParamValue>) =>
    runSql(c.resource, c.op.name, params).then((r) => ({
      ...r,
      data: { result: r.data, opName: c.op.name },
    })),
  );
  const fields = useFieldFeedback(state);
  if (!activeChoice)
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
          const r = readParams(new FormData(e.currentTarget), activeChoice.op.params, 'p-');
          if ('error' in r) {
            setProblem(r.error);
            return;
          }
          setProblem('');
          void run(activeChoice, r.params);
        }}
      >
        <SqlChoiceFields choices={choices} value={activeChoice} onChange={setChoice} prefix="p-" idBase="sql" fields={fields} />
        {problem && (
          <p class="field-error" role="alert">
            {problem}
          </p>
        )}
        <div class="form-actions">
          <SubmitButton busy={state.status === 'pending'}>{state.status === 'pending' ? 'Running…' : 'Run'}</SubmitButton>
        </div>
      </form>
      <ActionStatus
        state={state} inline={activeChoice.op.params.map((p) => sqlParamField(p.name))}
        pending="Running"
        announce={({ result }) =>
          `${result.rows.length} ${result.rows.length === 1 ? 'row' : 'rows'}${result.truncated ? ', more not shown' : ''}`
        }
        success={({ result, opName }) => <SqlTable result={result} caption={`Result of ${opName}`} />}
      />
    </>
  );
}
