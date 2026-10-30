/**
 * Create a resource or a new revision of one. Credentials are references (`env:NAME` or
 * `file:/path`) typed into write-only fields; the console never receives a credential value, and
 * a blank field on a revision keeps the current reference.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import type { Operation, Resource, ResourceKind } from '../lib/types.ts';
import { ActionStatus } from '../components/State.tsx';

const CREDENTIALS: Record<ResourceKind, { name: string; label: string; required: boolean }[]> = {
  sql: [{ name: 'database_url', label: 'Database connection', required: true }],
  vector: [{ name: 'database_url', label: 'Database connection', required: true }],
  model: [{ name: 'api_key', label: 'Provider key', required: false }],
};

const CAPABILITIES: Record<ResourceKind, Operation[]> = {
  sql: ['sql.query'],
  vector: ['vector.search'],
  model: ['model.generate', 'model.embed'],
};

const REF = /^(env:[A-Za-z_][A-Za-z0-9_]*|file:\/\S+)$/;

export function ResourceForm({
  kind,
  existing,
  onDone,
  onCancel,
}: {
  kind: ResourceKind;
  existing?: Resource;
  onDone: () => void;
  onCancel?: () => void;
}) {
  const [problem, setProblem] = useState('');
  const [state, run] = useAction((body: Record<string, unknown>) => {
    const path = existing ? `/admin/resources/${encodeURIComponent(existing.id)}/revisions` : '/admin/resources';
    return request<Resource>(path, { method: 'POST', body });
  }, onDone);
  const formId = existing ? `rev-${existing.id}` : `new-${kind}`;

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
    const credentials: Record<string, string> = {};
    for (const c of CREDENTIALS[kind]) {
      const v = String(f.get(`cred-${c.name}`) ?? '').trim();
      if (!v) {
        if (c.required && !existing) {
          setProblem(`${c.label} needs a reference.`);
          return;
        }
        continue;
      }
      if (!REF.test(v)) {
        setProblem(`${c.label} must be a reference such as env:NAME or file:/run/secrets/name, not a value.`);
        return;
      }
      credentials[c.name] = v;
    }
    const capabilities = CAPABILITIES[kind].filter((op) => f.get(`cap-${op}`) === 'on');
    setProblem('');
    const body: Record<string, unknown> = { config, capabilities };
    if (Object.keys(credentials).length > 0) body['credentials'] = credentials;
    if (!existing) Object.assign(body, { id: f.get('id'), kind, display_name: f.get('display_name') });
    void run(body);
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
        <>
          <label class="field">
            <span>Resource ID</span>
            <input name="id" required pattern="[a-z][a-z0-9\-]{1,39}" autocomplete="off" spellcheck={false} />
          </label>
          <label class="field">
            <span>Name</span>
            <input name="display_name" required autocomplete="off" />
          </label>
        </>
      )}
      {CREDENTIALS[kind].map((c) => {
        const current = existing?.credentials?.[c.name];
        return (
          <label class="field" key={c.name}>
            <span>
              {c.label} {c.required && !existing ? '' : '(optional)'}
            </span>
            <input
              name={`cred-${c.name}`}
              type="text"
              autocomplete="off"
              spellcheck={false}
              placeholder="env:NAME or file:/run/secrets/name"
              required={c.required && !existing}
            />
            <small>
              A reference the server resolves, never the secret itself. Write-only.
              {current && (
                <>
                  {' '}
                  Current: <code>{current.ref}</code> ({current.set ? 'resolves' : 'missing'}). Leave blank to keep it.
                </>
              )}
            </small>
          </label>
        );
      })}
      <fieldset class="field">
        <legend>Operations this resource offers</legend>
        {CAPABILITIES[kind].map((op) => (
          <label class="check" key={op}>
            <input type="checkbox" name={`cap-${op}`} defaultChecked={existing ? existing.capabilities.includes(op) : true} />
            <code>{op}</code>
          </label>
        ))}
      </fieldset>
      <label class="field">
        <span>Settings (JSON)</span>
        <textarea name="config" rows={8} spellcheck={false} defaultValue={JSON.stringify(existing?.config ?? {}, null, 2)} />
        <small>
          Limits, timeouts, model names and named operations. No secrets here; use the credential fields above. Saving creates a
          new revision; requests record the revision they used.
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
