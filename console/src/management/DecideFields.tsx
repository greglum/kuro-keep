/**
 * The Decide section of the model resource form: the model, its output cap and the output
 * contract (a label list, a score, or a JSON Schema). The contract is controlled by the form;
 * the model and cap are plain inputs read from the form on submit. Problems show beside the field
 * they belong to; the server checks every save again.
 */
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
  const { byRow, list } = labelProblems(rows);
  // Shown after a save attempt, not while a label is half typed.
  const problem = submitted ? list || [...byRow.values()][0] : '';
  return (
    <label class="field">
      <span id={`${id}-labels-label`}>Labels, one per line</span>
      <textarea
        aria-labelledby={`${id}-labels-label`}
        rows={6}
        spellcheck={false}
        value={rows.map((r) => r.text).join('\n')}
        aria-invalid={Boolean(problem)}
        aria-describedby={`${id}-labels-help${problem ? ` ${id}-labels-error` : ''}`}
        onInput={(e) => onChange(e.currentTarget.value.split('\n').map((t) => labelRow(t)))}
      />
      <small id={`${id}-labels-help`}>
        1 to {MAX_LABELS} unique labels of at most {MAX_LABEL_CHARS} characters, in order.
      </small>
      {problem && (
        <p id={`${id}-labels-error`} class="field-error">
          {problem}
        </p>
      )}
    </label>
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
