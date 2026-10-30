/**
 * Create a resource or a new revision of one. The server takes `{id, kind, display_name, config}`
 * or `{config, expected_revision}` and derives the operations from the config. The database
 * connection is a reference (`env:NAME` or `file:/path`) inside the config; the console never
 * receives a credential value, and a blank field on a revision keeps the current reference.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import { credentialsOf, type Resource, type ResourceKind } from '../lib/types.ts';
import { ActionStatus } from '../components/State.tsx';

/** A secret reference: `env:NAME` or `file:/path`, never the value. */
export const REF = /^(env:[A-Za-z_][A-Za-z0-9_]*|file:\/\S+)$/;
const NEEDS_DB: Record<ResourceKind, boolean> = { sql: true, vector: true, model: false };

/** The stored config with each `{ref, set}` view turned back into its reference string. */
function editableConfig(r: Resource | undefined): Record<string, unknown> {
  const out: Record<string, unknown> = { ...r?.config };
  if (r) for (const [k, c] of credentialsOf(r)) out[k] = c.ref;
  delete out['database_url'];
  return out;
}

export function ResourceForm({
  kind,
  existing,
  onDone,
  onCancel,
}: {
  kind: ResourceKind;
  existing?: Resource;
  onDone: (revision: number) => void;
  onCancel?: () => void;
}) {
  const [problem, setProblem] = useState('');
  const [state, run] = useAction(
    (body: Record<string, unknown>) => {
      const path = existing ? `/admin/resources/${encodeURIComponent(existing.id)}/revisions` : '/admin/resources';
      return request<Resource>(path, { method: 'POST', body });
    },
    (r) => onDone(r.current_revision),
  );
  const formId = existing ? `rev-${existing.id}` : `new-${kind}`;
  const current = existing ? credentialsOf(existing).find(([k]) => k === 'database_url')?.[1] : undefined;

  const submit = (form: HTMLFormElement) => {
    const f = new FormData(form);
    let config: unknown;
    try {
      config = JSON.parse(String(f.get('config') || '{}'));
    } catch {
      setProblem('Settings must be valid JSON.');
      return;
    }
    if (!config || typeof config !== 'object' || Array.isArray(config)) {
      setProblem('Settings must be a JSON object.');
      return;
    }
    const cfg = config as Record<string, unknown>;
    if (NEEDS_DB[kind]) {
      const v = String(f.get('database_url') ?? '').trim();
      if (v && !REF.test(v)) {
        setProblem('The database connection must be a reference such as env:NAME or file:/run/secrets/name, not a value.');
        return;
      }
      if (v) cfg['database_url'] = v;
      else if (current) cfg['database_url'] = current.ref;
      else {
        setProblem('The database connection needs a reference.');
        return;
      }
    }
    setProblem('');
    void run(
      existing
        ? { config: cfg, expected_revision: existing.current_revision }
        : { id: f.get('id'), kind, display_name: f.get('display_name'), config: cfg },
    );
  };

  return (
    <form
      class="form"
      aria-describedby={problem ? `${formId}-problem` : undefined}
      onSubmit={(e) => {
        e.preventDefault();
        submit(e.currentTarget);
      }}
    >
      {!existing && (
        <div class="form-row">
          <label class="field">
            <span>Resource ID</span>
            <input name="id" required pattern="[a-z][a-z0-9\-]{1,39}" autocomplete="off" spellcheck={false} />
          </label>
          <label class="field">
            <span>Name</span>
            <input name="display_name" required autocomplete="off" />
          </label>
        </div>
      )}
      {NEEDS_DB[kind] && (
        <label class="field">
          <span>Database connection{existing ? ' (optional)' : ''}</span>
          <input
            name="database_url"
            type="text"
            autocomplete="off"
            spellcheck={false}
            placeholder="env:NAME or file:/run/secrets/name"
            required={!existing}
          />
          <small>
            A reference the server resolves, never the secret itself.
            {current && (
              <>
                {' '}
                Current: <code>{current.ref}</code> ({current.set ? 'resolves' : 'does not resolve'}). Leave blank to keep it.
              </>
            )}
          </small>
        </label>
      )}
      <label class="field">
        <span>Settings (JSON)</span>
        <textarea name="config" rows={8} spellcheck={false} defaultValue={JSON.stringify(editableConfig(existing), null, 2)} />
        <small>
          Limits, timeouts, model names and named operations. The server works out which operations the resource offers from these
          settings. Saving creates a new revision; requests record the revision they used.
        </small>
      </label>
      {problem && (
        <p id={`${formId}-problem`} class="field-error" role="alert">
          {problem}
        </p>
      )}
      <ActionStatus state={state} pending="Saving" success={(r) => <p>Saved revision {r.current_revision}.</p>} />
      <div class="form-actions">
        <button type="submit" class="button button-primary" disabled={state.status === 'pending'}>
          {existing ? 'Save revision' : 'Add resource'}
        </button>
        {onCancel && (
          <button type="button" class="button" onClick={onCancel}>
            Cancel
          </button>
        )}
      </div>
    </form>
  );
}
