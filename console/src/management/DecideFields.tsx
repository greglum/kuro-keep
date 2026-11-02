/**
 * The Decide section of the model resource form: the model, its output cap and the output
 * contract (a label list, a score, or a JSON Schema). The contract is controlled by the form;
 * the model and cap are plain inputs read from the form on submit. Problems show beside the field
 * they belong to; the server checks every save again.
 */
import { useEffect, useState } from 'preact/hooks';
import { count } from '../lib/format.ts';
import {
  DEFAULT_MAX_TOKENS,
  MAX_DEPTH,
  MAX_LABELS,
  MAX_LABEL_CHARS,
  MAX_MAX_TOKENS,
  MAX_PROPERTIES,
  MAX_SCHEMA_BYTES,
  labelProblems,
  labelRow,
  parseSchema,
  type DecideDraft,
  type LabelRow,
  type OutputKind,
} from './decideContract.ts';

const KINDS: { id: OutputKind; label: string; help: string }[] = [
  { id: 'label', label: 'A label', help: 'The model picks exactly one label from your list.' },
  { id: 'score', label: 'A score', help: 'A number from 0 to 1.' },
  { id: 'json', label: 'JSON', help: 'A value that matches your JSON Schema.' },
];

export function DecideFields({
  formId,
  draft,
  onChange,
  model,
  maxTokens,
  submitted,
}: {
  formId: string;
  draft: DecideDraft;
  onChange: (next: DecideDraft) => void;
  /** Stored values for the plain inputs. */
  model: string;
  maxTokens: number | null | undefined;
  /** A save was tried: show problems on untouched empty rows too. */
  submitted: boolean;
}) {
  const id = `${formId}-decide`;
  return (
    <fieldset class="field decide">
      <legend>Decisions</legend>
      <div class="form-row">
        <label class="field">
          <span>Decision model</span>
          <input name="decide_model" required autocomplete="off" spellcheck={false} defaultValue={model} />
          <small>The provider’s model name or ID. It answers on the connection’s text generation endpoint.</small>
        </label>
        <label class="field field-narrow">
          <span>Longest answer, in tokens (optional)</span>
          <input
            name="decide_max_tokens"
            type="number"
            min={1}
            max={MAX_MAX_TOKENS}
            step={1}
            inputMode="numeric"
            placeholder={String(DEFAULT_MAX_TOKENS)}
            defaultValue={maxTokens ? String(maxTokens) : ''}
          />
          <small>
            1 to {count(MAX_MAX_TOKENS)}. Default {DEFAULT_MAX_TOKENS}, capped by the server.
          </small>
        </label>
      </div>
      <fieldset class="field">
        <legend>The model answers with</legend>
        {KINDS.map((k) => (
          <label key={k.id} class="check">
            <input
              type="radio"
              name={`${id}-kind`}
              checked={draft.kind === k.id}
              onChange={() => onChange({ ...draft, kind: k.id })}
            />
            <span>
              {k.label} <span class="dim">{k.help}</span>
            </span>
          </label>
        ))}
      </fieldset>
      {draft.kind === 'label' && (
        <LabelEditor id={id} rows={draft.labels} submitted={submitted} onChange={(labels) => onChange({ ...draft, labels })} />
      )}
      {draft.kind === 'json' && (
        <SchemaEditor id={id} text={draft.schemaText} onChange={(schemaText) => onChange({ ...draft, schemaText })} />
      )}
      <p class="small">
        An answer that does not match is refused and still charged, since the provider charged for it. Apps and people need their
        own <code>model.decide</code> grants.
      </p>
    </fieldset>
  );
}

type Focus = { row: number; part: 'input' | 'up' | 'down' } | 'add' | null;

function LabelEditor({
  id,
  rows,
  submitted,
  onChange,
}: {
  id: string;
  rows: LabelRow[];
  submitted: boolean;
  onChange: (rows: LabelRow[]) => void;
}) {
  // Set with the change that moves the focused control; a new object each time, so the effect runs.
  const [focusTo, setFocusTo] = useState<Focus>(null);
  useEffect(() => {
    const f = focusTo;
    if (!f) return;
    const target = f === 'add' ? `${id}-add` : `${id}-label-${f.row}-${f.part}`;
    const el = document.getElementById(target) as HTMLButtonElement | HTMLInputElement | null;
    // A move to the first or last place disables that button: land on the label instead.
    if (el && !(el as HTMLButtonElement).disabled) el.focus();
    else if (f !== 'add') document.getElementById(`${id}-label-${f.row}-input`)?.focus();
  }, [focusTo, id]);
  const { byRow, list } = labelProblems(rows);
  const move = (i: number, by: -1 | 1) => {
    const next = [...rows];
    const [r] = next.splice(i, 1);
    if (!r) return;
    next.splice(i + by, 0, r);
    setFocusTo({ row: r.id, part: by < 0 ? 'up' : 'down' });
    onChange(next);
  };
  const remove = (i: number) => {
    const after = rows[i + 1] ?? rows[i - 1];
    setFocusTo(after ? { row: after.id, part: 'input' } : 'add');
    onChange(rows.filter((_, j) => j !== i));
  };
  const add = () => {
    const r = labelRow();
    setFocusTo({ row: r.id, part: 'input' });
    onChange([...rows, r]);
  };
  return (
    <fieldset class="field" aria-describedby={`${id}-labels-help`}>
      <legend>Labels</legend>
      <p class="small" id={`${id}-labels-help`}>
        1 to {MAX_LABELS} unique labels of at most {MAX_LABEL_CHARS} characters, in the order you want them listed. Spaces around
        a label are removed on save.
      </p>
      <ol class="label-list">
        {rows.map((r, i) => {
          const name = r.text.trim() || `label ${i + 1}`;
          const problem = byRow.get(r.id);
          const show = Boolean(problem) && (submitted || r.text !== '');
          const errId = `${id}-label-${r.id}-error`;
          return (
            <li key={r.id}>
              <div class="label-row">
                <input
                  id={`${id}-label-${r.id}-input`}
                  aria-label={`Label ${i + 1}`}
                  value={r.text}
                  autocomplete="off"
                  spellcheck={false}
                  aria-invalid={show}
                  aria-describedby={show ? errId : undefined}
                  onInput={(e) => onChange(rows.map((x) => (x.id === r.id ? { ...x, text: e.currentTarget.value } : x)))}
                />
                <button
                  id={`${id}-label-${r.id}-up`}
                  type="button"
                  class="button button-small"
                  disabled={i === 0}
                  onClick={() => move(i, -1)}
                >
                  Up<span class="visually-hidden">: move {name} up</span>
                </button>
                <button
                  id={`${id}-label-${r.id}-down`}
                  type="button"
                  class="button button-small"
                  disabled={i === rows.length - 1}
                  onClick={() => move(i, 1)}
                >
                  Down<span class="visually-hidden">: move {name} down</span>
                </button>
                <button type="button" class="button button-small" onClick={() => remove(i)}>
                  Remove<span class="visually-hidden"> {name}</span>
                </button>
              </div>
              {show && (
                <p id={errId} class="field-error">
                  {problem}
                </p>
              )}
            </li>
          );
        })}
      </ol>
      <div class="form-actions">
        <button id={`${id}-add`} type="button" class="button button-small" onClick={add} disabled={rows.length >= MAX_LABELS}>
          Add label
        </button>
        <span class="small" aria-live="polite">
          {rows.length} of {MAX_LABELS}
        </span>
      </div>
      {list && <p class="field-error">{list}</p>}
    </fieldset>
  );
}

function SchemaEditor({ id, text, onChange }: { id: string; text: string; onChange: (text: string) => void }) {
  const { error } = parseSchema(text);
  return (
    <label class="field">
      <span id={`${id}-schema-label`}>JSON Schema</span>
      <textarea
        class="code-input"
        aria-labelledby={`${id}-schema-label`}
        rows={12}
        value={text}
        spellcheck={false}
        autocomplete="off"
        aria-invalid={Boolean(error)}
        aria-describedby={`${id}-schema-help${error ? ` ${id}-schema-error` : ''}`}
        onInput={(e) => onChange(e.currentTarget.value)}
      />
      <small id={`${id}-schema-help`}>
        One <code>type</code> per node: object, array, string, number, integer, boolean or null. Allowed keywords: properties,
        required and additionalProperties: false (objects), items (arrays), maxLength (strings), minimum and maximum (numbers),
        enum and description. At most {MAX_SCHEMA_BYTES / 1024} KiB,
        {MAX_DEPTH} levels deep and {MAX_PROPERTIES} properties per object.
      </small>
      {error && (
        <p id={`${id}-schema-error`} class="field-error">
          {error}
        </p>
      )}
    </label>
  );
}
