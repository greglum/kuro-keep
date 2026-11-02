/**
 * Named operations of a SQL resource: add and remove them, and edit each one's name, description,
 * statement and typed parameters. The server checks each statement on save. Focus follows the
 * control a removal takes away.
 */
import { useEffect, useState } from 'preact/hooks';
import { ENGINES, emptyOperation, emptyParam, type Engine, type OperationDraft, type ParamDraft } from './sqlConfig.ts';
import { SqlParamsEditor } from './SqlParamsEditor.tsx';

export function SqlOperationsEditor({
  idBase,
  engine,
  operations,
  onChange,
  onTry,
}: {
  idBase: string;
  engine: Engine;
  operations: OperationDraft[];
  onChange: (ops: OperationDraft[]) => void;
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
                    id={opId(o.key, 'sql')}
                    class="code-input"
                    rows={5}
                    spellcheck={false}
                    value={o.sql}
                    onInput={(e) => patchOp(o.key, { sql: e.currentTarget.value })}
                  />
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
