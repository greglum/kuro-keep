/**
 * Create a SQL resource or a new revision of one, as a form over the config in docs/SQL.md:
 * engine, connection reference, schema, limits and named operations. On a saved resource the schema
 * browser sits beside the statements, and the dry run tries the settings in the form before they
 * are saved. The connection is a reference the
 * server resolves; the console never sees the secret, and a blank field keeps the current one.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import { credentialsOf, type Resource } from '../lib/types.ts';
import { ActionStatus, FieldError, fieldError, fieldFix, fieldProps, useFieldFeedback } from '../components/State.tsx';
import type { ParamField } from '../app/SqlPanel.tsx';
import { ENGINES, ENGINE_IDS, draftOf, sqlSettings, type Engine, type SqlDraft } from './sqlConfig.ts';
import { SqlOperationsEditor } from './SqlOperationsEditor.tsx';
import { SqlSchemaBrowser } from './SqlSchemaBrowser.tsx';
import { SqlDryRun, type TryOperation } from './SqlDryRun.tsx';
import { SubmitButton } from '../components/Controls.tsx';

function tryOperations(d: SqlDraft): TryOperation[] {
  return d.operations.map((o) => ({
    key: o.key,
    name: o.name.trim(),
    ...(o.description.trim() ? { description: o.description.trim() } : {}),
    params: o.params.map((p): ParamField => {
      const f: ParamField = { name: p.name.trim(), type: p.type, required: p.required };
      if (p.type === 'text' && p.max_len) f.max_len = Number(p.max_len);
      if (p.type === 'int' && p.min) f.min = Number(p.min);
      if (p.type === 'int' && p.max) f.max = Number(p.max);
      return f;
    }),
  }));
}

export function SqlResourceForm({
  existing,
  onDone,
  onCancel,
}: {
  existing?: Resource;
  onDone: (revision: number) => void;
  onCancel?: () => void;
}) {
  const formId = existing ? `rev-${existing.id}` : 'new-sql';
  const current = existing ? credentialsOf(existing).find(([k]) => k === 'database_url')?.[1] : undefined;
  const [draft, setDraft] = useState<SqlDraft>(() => draftOf(existing));
  const [dbRef, setDbRef] = useState('');
  const [problem, setProblem] = useState('');
  const [tryKey, setTryKey] = useState<string | undefined>(undefined);
  const [state, run] = useAction(
    (body: Record<string, unknown>) => {
      const path = existing ? `/admin/resources/${encodeURIComponent(existing.id)}/revisions` : '/admin/resources';
      return request<Resource>(path, { method: 'POST', body });
    },
    (r) => onDone(r.current_revision),
  );

  const set = (patch: Partial<SqlDraft>) => setDraft((d) => ({ ...d, ...patch }));
  const info = ENGINES[draft.engine];

  /** The config to save or try, with the connection reference, or why it cannot be sent. */
  const build = () => sqlSettings(draft, dbRef, current?.ref);

  const fields = useFieldFeedback(state);
  return (
    <>
      <form
        class="form"
        aria-describedby={problem ? `${formId}-problem` : undefined}
        onSubmit={(e) => {
          e.preventDefault();
          const f = new FormData(e.currentTarget);
          const b = build();
          if ('problem' in b) return setProblem(b.problem);
          setProblem('');
          void run(
            existing
              ? { config: b.config, expected_revision: existing.current_revision }
              : { id: f.get('id'), kind: 'sql', display_name: f.get('display_name'), config: b.config },
          );
        }}
      >
        {!existing && (
          <div class="form-row">
            <label class="field">
              <span>Resource ID</span>
              <input
                name="id"
                required
                pattern="[a-z][a-z0-9\-]{1,39}"
                autocomplete="off"
                spellcheck={false}
                {...fieldProps(fieldError(state, 'id'), `${formId}-id-error`)}
              />
              <FieldError id={`${formId}-id-error`} message={fieldError(state, 'id')} fix={fieldFix(state, 'id')} />
            </label>
            <label class="field">
              <span>Name</span>
              <input {...fields.props('display_name')} name="display_name" required autocomplete="off" />
              {fields.error('display_name')}
            </label>
          </div>
        )}
        <div class="form-grid-2">
          <label class="field">
            <span>Engine</span>
            <select value={draft.engine} onChange={(e) => set({ engine: e.currentTarget.value as Engine })}>
              {ENGINE_IDS.map((id) => (
                <option key={id} value={id}>
                  {ENGINES[id].label}
                </option>
              ))}
            </select>
            <small>Placeholders: {info.placeholder}</small>
          </label>
          <label class="field">
            <span>Schema</span>
            <input
              value={draft.schema}
              required
              pattern="[a-z_][a-z0-9_]{0,62}"
              autocomplete="off"
              spellcheck={false}
              onInput={(e) => set({ schema: e.currentTarget.value })}
            />
            <small>{info.schema} A lowercase identifier.</small>
          </label>
        </div>
        <label class="field">
          <span>Database connection{existing ? ' (optional)' : ''}</span>
          <input
            type="text"
            autocomplete="off"
            spellcheck={false}
            placeholder={`env:KUROKEEP_NAME or ${info.connectionExample}`}
            required={!existing}
            value={dbRef}
            onInput={(e) => setDbRef(e.currentTarget.value)}
          />
          <small>
            A reference the server resolves, never the secret itself. Use <code>env:KUROKEEP_&lt;NAME&gt;</code> (legacy{' '}
            <code>env:KUROGATE_*</code> / <code>env:MW_*</code> also work) or a <code>file:</code> path. {info.connection}
            {current && (
              <>
                {' '}
                Current: <code>{current.ref}</code> ({current.set ? 'resolves' : 'does not resolve'}). Leave blank to keep it.
              </>
            )}
          </small>
        </label>
        <fieldset class="field">
          <legend>Limits (optional)</legend>
          <div class="form-grid">
            <label class="field">
              <span>Rows</span>
              <input
                type="number"
                min={1}
                step={1}
                value={draft.max_rows}
                onInput={(e) => set({ max_rows: e.currentTarget.value })}
              />
            </label>
            <label class="field">
              <span>Bytes</span>
              <input
                type="number"
                min={1}
                step={1}
                value={draft.max_bytes}
                onInput={(e) => set({ max_bytes: e.currentTarget.value })}
              />
            </label>
            <label class="field">
              <span>Time (ms)</span>
              <input
                type="number"
                min={1}
                step={1}
                value={draft.timeout_ms}
                onInput={(e) => set({ timeout_ms: e.currentTarget.value })}
              />
            </label>
          </div>
          <small>Blank uses the deployment limit; a value above it is capped.</small>
        </fieldset>
        {existing && <SqlSchemaBrowser resourceId={existing.id} revision={existing.current_revision} />}
        <SqlOperationsEditor
          idBase={formId}
          engine={draft.engine}
          operations={draft.operations}
          onChange={(ops) => set({ operations: ops })}
          {...(existing
            ? {
                onTry: (key: string) => {
                  setTryKey(key);
                  requestAnimationFrame(() => document.getElementById(`${formId}-try-op`)?.focus());
                },
              }
            : {})}
        />
        {problem && (
          <p id={`${formId}-problem`} class="field-error" role="alert">
            {problem}
          </p>
        )}
        <ActionStatus
          state={state}
          inline={existing ? ['display_name'] : ['id', 'display_name']}
          pending="Saving"
          success={(r) => <p>Saved revision {r.current_revision}.</p>}
        />
        <div class="form-actions">
          <SubmitButton busy={state.status === 'pending'}>{existing ? 'Save revision' : 'Add resource'}</SubmitButton>
          {onCancel && (
            <button type="button" class="button" onClick={onCancel}>
              Cancel
            </button>
          )}
        </div>
      </form>
      {existing && (
        <section class="sql-try-section" aria-labelledby={`${formId}-try`}>
          <h5 id={`${formId}-try`}>Try before saving</h5>
          <SqlDryRun
            resourceId={existing.id}
            idBase={`${formId}-try`}
            operations={tryOperations(draft)}
            {...(tryKey ? { selected: tryKey } : {})}
            onSelect={setTryKey}
            proposed={build}
          />
        </section>
      )}
    </>
  );
}
