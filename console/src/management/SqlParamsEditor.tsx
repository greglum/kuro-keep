/**
 * The typed parameters of one SQL operation, in binding order: the first binds $1, the first ?,
 * or @P1. Text needs a maximum length; whole numbers take optional bounds.
 */
import { paramsEmptyText, type ParamDraft, type ParamType } from './sqlConfig.ts';

const TYPE_LABEL: Record<ParamType, string> = { text: 'Text', int: 'Whole number', bool: 'Yes or no', date: 'Date' };

export function SqlParamsEditor({
  idBase,
  opLabel,
  params,
  onChange,
  onAdd,
  onRemove,
}: {
  idBase: string;
  opLabel: string;
  params: ParamDraft[];
  onChange: (key: string, patch: Partial<ParamDraft>) => void;
  onAdd: () => void;
  onRemove: (key: string) => void;
}) {
  const empty = paramsEmptyText(params);
  return (
    <fieldset class="field">
      <legend>Parameters</legend>
      {empty !== null ? (
        <p class="small">{empty}</p>
      ) : (
        <ol class="sql-params">
          {params.map((p, i) => {
            const id = `${idBase}-p-${p.key}`;
            const name = p.name || `parameter ${i + 1}`;
            return (
              <li key={p.key} class="sql-param">
                <span class="sql-param-pos" aria-hidden="true">
                  {i + 1}
                </span>
                <label class="field">
                  <span>Name</span>
                  <input
                    id={`${id}-name`}
                    value={p.name}
                    autocomplete="off"
                    spellcheck={false}
                    aria-describedby={`${id}-pos`}
                    onInput={(e) => onChange(p.key, { name: e.currentTarget.value })}
                  />
                  <span id={`${id}-pos`} class="visually-hidden">
                    Binds placeholder {i + 1} of {opLabel}
                  </span>
                </label>
                <label class="field">
                  <span>Type</span>
                  <select value={p.type} onChange={(e) => onChange(p.key, { type: e.currentTarget.value as ParamType })}>
                    {(Object.keys(TYPE_LABEL) as ParamType[]).map((t) => (
                      <option key={t} value={t}>
                        {TYPE_LABEL[t]}
                      </option>
                    ))}
                  </select>
                </label>
                {p.type === 'text' && (
                  <label class="field">
                    <span>Max length</span>
                    <input
                      type="number"
                      min={1}
                      max={10000}
                      step={1}
                      required
                      value={p.max_len}
                      onInput={(e) => onChange(p.key, { max_len: e.currentTarget.value })}
                    />
                  </label>
                )}
                {p.type === 'int' && (
                  <>
                    <label class="field">
                      <span>Min (optional)</span>
                      <input
                        type="number"
                        step={1}
                        value={p.min}
                        onInput={(e) => onChange(p.key, { min: e.currentTarget.value })}
                      />
                    </label>
                    <label class="field">
                      <span>Max (optional)</span>
                      <input
                        type="number"
                        step={1}
                        value={p.max}
                        onInput={(e) => onChange(p.key, { max: e.currentTarget.value })}
                      />
                    </label>
                  </>
                )}
                <label class="check">
                  <input
                    type="checkbox"
                    checked={p.required}
                    onChange={(e) => onChange(p.key, { required: e.currentTarget.checked })}
                  />{' '}
                  Required
                </label>
                <button type="button" class="button button-small" onClick={() => onRemove(p.key)}>
                  Remove
                  <span class="visually-hidden">
                    {' '}
                    {name} from {opLabel}
                  </span>
                </button>
              </li>
            );
          })}
        </ol>
      )}
      <div class="form-actions">
        <button id={`${idBase}-add-param`} type="button" class="button button-small" onClick={onAdd}>
          Add parameter<span class="visually-hidden"> to {opLabel}</span>
        </button>
      </div>
      <small>A missing optional parameter binds NULL.</small>
    </fieldset>
  );
}
