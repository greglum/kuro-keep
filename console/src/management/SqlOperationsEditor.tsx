/**
 * Named operations of a SQL resource: add, remove and reorder them, and edit each one's name,
 * description, statement and typed parameters. The placeholder check under each statement is the
 * server's save rule, run while typing. Focus follows the control a change moves or removes.
 */
import { useEffect, useState } from 'preact/hooks';
import {
  ENGINES,
  emptyOperation,
  emptyParam,
  placeholdersUsed,
  statementProblem,
  type Engine,
  type OperationDraft,
  type ParamDraft,
} from './sqlConfig.ts';
import { SqlParamsEditor } from './SqlParamsEditor.tsx';

/** Where the cursor was in a statement when it lost focus, for inserting a column name. */
export interface SqlCursor {
  key: string;
  start: number;
  end: number;
}

export const sqlFieldId = (idBase: string, key: string) => `${idBase}-op-${key}-sql`;

export function SqlOperationsEditor({
  idBase,
  engine,
  operations,
  onChange,
  onCursor,
  onTry,
}: {
  idBase: string;
  engine: Engine;
  operations: OperationDraft[];
  onChange: (ops: OperationDraft[]) => void;
  onCursor: (c: SqlCursor) => void;
  /** Opens the dry run on this operation; absent while the resource is not saved yet. */
  onTry?: (key: string) => void;
}) {
  // An element id to focus after the change that moved or removed the focused control.
  const [focusTo, setFocusTo] = useState<{ id: string } | null>(null);
  useEffect(() => {
    if (focusTo) document.getElementById(focusTo.id)?.focus();
  }, [focusTo]);
  const opId = (key: string, part: string) => `${idBase}-op-${key}-${part}`;

  const patchOp = (key: string, patch: Partial<OperationDraft>) =>
    onChange(operations.map((o) => (o.key === key ? { ...o, ...patch } : o)));
  const patchParam = (opKey: string, pKey: string, patch: Partial<ParamDraft>) =>
    onChange(
      operations.map((o) =>
        o.key === opKey ? { ...o, params: o.params.map((p) => (p.key === pKey ? { ...p, ...patch } : p)) } : o,
      ),
    );
  const move = (i: number, by: -1 | 1) => {
    const next = [...operations];
    const [op] = next.splice(i, 1);
    if (!op) return;
    next.splice(i + by, 0, op);
    onChange(next);
    // Keep focus on the same button unless the move disabled it.
    const at = i + by;
    const button = by === -1 ? (at === 0 ? 'down' : 'up') : at === next.length - 1 ? 'up' : 'down';
    setFocusTo({ id: opId(op.key, button) });
  };
  const remove = (i: number) => {
    const next = operations.filter((_, j) => j !== i);
    onChange(next);
    const neighbour = next[i] ?? next[i - 1];
    setFocusTo({ id: neighbour ? opId(neighbour.key, 'name') : `${idBase}-add-op` });
  };
  const add = () => {
    const op = emptyOperation();
    onChange([...operations, op]);
    setFocusTo({ id: opId(op.key, 'name') });
  };

  return (
    <fieldset class="field">
      <legend>Operations</legend>
      <small>Apps call these by name with typed parameters; they never send SQL. {ENGINES[engine].rule}</small>
      <ol class="sql-ops">
        {operations.map((o, i) => {
          const label = o.name || `operation ${i + 1}`;
          const problem = o.sql.trim() === '' ? null : statementProblem(engine, o);
          const used = placeholdersUsed(engine, o.sql);
          return (
            <li key={o.key}>
              <fieldset class="sql-op">
                <legend>
                  Operation {i + 1}
                  {o.name && (
                    <>
                      : <code>{o.name}</code>
                    </>
                  )}
                </legend>
                <div class="form-grid-2">
                  <label class="field">
                    <span>Name</span>
                    <input
                      id={opId(o.key, 'name')}
                      value={o.name}
                      autocomplete="off"
                      spellcheck={false}
                      placeholder="by_region"
                      onInput={(e) => patchOp(o.key, { name: e.currentTarget.value })}
                    />
                    <small>Lowercase letters, digits and _.</small>
                  </label>
                  <label class="field">
                    <span>Row limit (optional)</span>
                    <input
                      type="number"
                      min={1}
                      step={1}
                      value={o.max_rows}
                      onInput={(e) => patchOp(o.key, { max_rows: e.currentTarget.value })}
                    />
                    <small>At most the resource’s limit.</small>
                  </label>
                </div>
                <label class="field">
                  <span>Description (optional)</span>
                  <input value={o.description} onInput={(e) => patchOp(o.key, { description: e.currentTarget.value })} />
                  <small>App users see this next to the name; they never see the statement.</small>
                </label>
                <label class="field">
                  <span>Statement</span>
                  <textarea
                    id={sqlFieldId(idBase, o.key)}
                    class="code-input"
                    rows={5}
                    spellcheck={false}
                    value={o.sql}
                    aria-invalid={problem ? true : undefined}
                    aria-describedby={opId(o.key, 'check')}
                    onInput={(e) => patchOp(o.key, { sql: e.currentTarget.value })}
                    onBlur={(e) =>
                      onCursor({ key: o.key, start: e.currentTarget.selectionStart, end: e.currentTarget.selectionEnd })
                    }
                  />
                  <small id={opId(o.key, 'check')} class={problem ? 'field-error' : undefined}>
                    {problem ??
                      `${used} ${ENGINES[engine].placeholder.split(',')[0]} ${used === 1 ? 'placeholder' : 'placeholders'}, ${o.params.length} ${o.params.length === 1 ? 'parameter' : 'parameters'}.`}
                  </small>
                </label>
                <SqlParamsEditor
                  idBase={opId(o.key, 'params')}
                  opLabel={label}
                  params={o.params}
                  onChange={(pKey, patch) => patchParam(o.key, pKey, patch)}
                  onAdd={() => {
                    const p = emptyParam();
                    patchOp(o.key, { params: [...o.params, p] });
                    setFocusTo({ id: `${opId(o.key, 'params')}-p-${p.key}-name` });
                  }}
                  onRemove={(pKey) => {
                    patchOp(o.key, { params: o.params.filter((p) => p.key !== pKey) });
                    setFocusTo({ id: `${opId(o.key, 'params')}-add-param` });
                  }}
                />
                <div class="form-actions">
                  {onTry && (
                    <button type="button" class="button button-small" onClick={() => onTry(o.key)}>
                      Try it<span class="visually-hidden"> ({label})</span>
                    </button>
                  )}
                  <button
                    id={opId(o.key, 'up')}
                    type="button"
                    class="button button-small"
                    disabled={i === 0}
                    onClick={() => move(i, -1)}
                  >
                    Move up<span class="visually-hidden"> {label}</span>
                  </button>
                  <button
                    id={opId(o.key, 'down')}
                    type="button"
                    class="button button-small"
                    disabled={i === operations.length - 1}
                    onClick={() => move(i, 1)}
                  >
                    Move down<span class="visually-hidden"> {label}</span>
                  </button>
                  <button type="button" class="button button-small" disabled={operations.length === 1} onClick={() => remove(i)}>
                    Remove<span class="visually-hidden"> {label}</span>
                  </button>
                </div>
              </fieldset>
            </li>
          );
        })}
      </ol>
      <div class="form-actions">
        <button id={`${idBase}-add-op`} type="button" class="button button-small" onClick={add}>
          Add operation
        </button>
      </div>
    </fieldset>
  );
}
