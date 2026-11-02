/**
 * Create a SQL resource or a new revision of one, as a form over the config in docs/SQL.md:
 * engine, connection reference, schema, limits and named operations. A JSON view edits the same
 * config as text. On a saved resource the schema browser sits beside the statements, and the dry
 * run tries the settings in the form before they are saved. The connection is a reference the
 * server resolves; the console never sees the secret, and a blank field keeps the current one.
 */
import { useEffect, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import { credentialsOf, type Resource } from '../lib/types.ts';
import { ActionStatus, FieldError, fieldError, fieldProps } from '../components/State.tsx';
import type { ParamField } from '../app/SqlPanel.tsx';
import { REF } from './ResourceForm.tsx';
import {
  ENGINES,
  ENGINE_IDS,
  configOf,
  draftFromConfig,
  draftOf,
  draftProblem,
  type Engine,
  type SqlDraft,
} from './sqlConfig.ts';
import { SqlOperationsEditor, sqlFieldId, type SqlCursor } from './SqlOperationsEditor.tsx';
import { SqlSchemaBrowser } from './SqlSchemaBrowser.tsx';
import { SqlDryRun, savedOperations, type TryOperation } from './SqlDryRun.tsx';
import { SubmitButton } from '../components/Controls.tsx';

type Parsed = { config: Record<string, unknown> } | { problem: string };

function parseJson(text: string): Parsed {
  try {
    const v: unknown = JSON.parse(text);
    if (v && typeof v === 'object' && !Array.isArray(v)) return { config: v as Record<string, unknown> };
  } catch {
    // Reported below.
  }
  return { problem: 'Settings must be a valid JSON object.' };
}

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
  const [json, setJson] = useState<string | null>(null);
  const [dbRef, setDbRef] = useState('');
  const [problem, setProblem] = useState('');
  const [cursor, setCursor] = useState<SqlCursor | null>(null);
  const [caret, setCaret] = useState<{ key: string; at: number } | null>(null);
  const [tryKey, setTryKey] = useState<string | undefined>(undefined);
  const [state, run] = useAction(
    (body: Record<string, unknown>) => {
      const path = existing ? `/admin/resources/${encodeURIComponent(existing.id)}/revisions` : '/admin/resources';
      return request<Resource>(path, { method: 'POST', body });
    },
    (r) => onDone(r.current_revision),
  );
  useEffect(() => {
    if (!caret) return;
    const el = document.getElementById(sqlFieldId(formId, caret.key));
    if (el instanceof HTMLTextAreaElement) {
      el.focus();
      el.setSelectionRange(caret.at, caret.at);
    }
  }, [caret, formId]);

  const set = (patch: Partial<SqlDraft>) => setDraft((d) => ({ ...d, ...patch }));
  const info = ENGINES[draft.engine];

  /** The config to save or try, with the connection reference, or why it cannot be sent. */
  const build = (): Parsed => {
    let config: Record<string, unknown>;
    if (json === null) {
      const p = draftProblem(draft);
      if (p) return { problem: p };
      config = configOf(draft);
    } else {
      const p = parseJson(json);
      if ('problem' in p) return p;
      config = { ...p.config };
    }
    const ref = dbRef.trim();
    if (ref && !REF.test(ref))
      return { problem: 'The database connection must be a reference such as env:NAME or file:/run/secrets/name, not a value.' };
    if (ref) config['database_url'] = ref;
    else if (current) config['database_url'] = current.ref;
    else return { problem: 'The database connection needs a reference.' };
    return { config };
  };

  const toggleJson = () => {
    if (json === null) {
      setJson(JSON.stringify(configOf(draft), null, 2));
      setProblem('');
      return;
    }
    const p = parseJson(json);
    if ('problem' in p) return setProblem(p.problem);
    setDraft(draftFromConfig(p.config));
    setJson(null);
    setProblem('');
  };

  const insert = (text: string) => {
    const c = cursor;
    if (!c) return;
    setDraft((d) => ({
      ...d,
      operations: d.operations.map((o) =>
        o.key === c.key ? { ...o, sql: o.sql.slice(0, c.start) + text + o.sql.slice(c.end) } : o,
      ),
    }));
    const at = c.start + text.length;
    setCursor({ key: c.key, start: at, end: at });
    setCaret({ key: c.key, at });
  };
  const cursorOp = cursor ? draft.operations.find((o) => o.key === cursor.key) : undefined;

  const jsonOps = json === null ? null : parseJson(json);
  const operations = jsonOps === null ? tryOperations(draft) : 'config' in jsonOps ? savedOperations(jsonOps.config) : [];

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
              <FieldError id={`${formId}-id-error`} message={fieldError(state, 'id')} />
            </label>
            <label class="field">
              <span>Name</span>
              <input name="display_name" required autocomplete="off" />
            </label>
          </div>
        )}
        {json === null && (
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
        )}
        <label class="field">
          <span>Database connection{existing ? ' (optional)' : ''}</span>
          <input
            type="text"
            autocomplete="off"
            spellcheck={false}
            placeholder={`env:NAME or ${info.connectionExample}`}
            required={!existing}
            value={dbRef}
            onInput={(e) => setDbRef(e.currentTarget.value)}
          />
          <small>
            A reference the server resolves, never the secret itself. {info.connection}
            {current && (
              <>
                {' '}
                Current: <code>{current.ref}</code> ({current.set ? 'resolves' : 'does not resolve'}). Leave blank to keep it.
              </>
            )}
          </small>
        </label>
        {json === null && (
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
        )}
        <div class="form-actions">
          <button type="button" class="button button-small button-quiet" onClick={toggleJson}>
            {json === null ? 'Edit as JSON' : 'Back to the form'}
          </button>
        </div>
        {json === null ? (
          <>
            {existing && (
              <SqlSchemaBrowser
                resourceId={existing.id}
                revision={existing.current_revision}
                target={cursor ? { label: cursorOp?.name || 'the statement last edited', insert } : null}
              />
            )}
            <SqlOperationsEditor
              idBase={formId}
              engine={draft.engine}
              operations={draft.operations}
              onChange={(ops) => set({ operations: ops })}
              onCursor={setCursor}
              {...(existing
                ? {
                    onTry: (key: string) => {
                      setTryKey(key);
                      requestAnimationFrame(() => document.getElementById(`${formId}-try-op`)?.focus());
                    },
                  }
                : {})}
            />
          </>
        ) : (
          <label class="field">
            <span>Settings (JSON)</span>
            <textarea
              class="code-input"
              rows={14}
              spellcheck={false}
              value={json}
              onInput={(e) => setJson(e.currentTarget.value)}
            />
            <small>
              The whole config except the connection, which stays in its own field. Fields the form does not know are dropped when
              you go back to it.
            </small>
          </label>
        )}
        {problem && (
          <p id={`${formId}-problem`} class="field-error" role="alert">
            {problem}
          </p>
        )}
        <ActionStatus
          state={state}
          inline={existing ? [] : ['id']}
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
            operations={operations}
            {...(tryKey ? { selected: tryKey } : {})}
            onSelect={setTryKey}
            proposed={build}
          />
        </section>
      )}
    </>
  );
}
