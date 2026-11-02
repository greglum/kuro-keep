/**
 * Create or edit a connection. The preset decides which fields show and their defaults. An edit
 * sends only the fields that changed, `null` to clear an endpoint, region or API version, and the
 * auth block again with the stored reference when the secret field is left blank. The console
 * never sees a key, only its reference.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import type { AuthKind, Connection } from '../lib/types.ts';
import { ActionStatus, FieldError, fieldError, fieldProps } from '../components/State.tsx';
import {
  AUTH_LABELS,
  PRESETS,
  SECRET_REF,
  baseUrlProblem,
  presetById,
  presetOf,
  type PresetId,
  type PresetSpec,
} from './connectionPresets.ts';
import { SubmitButton } from '../components/Controls.tsx';

type Body = Record<string, unknown>;

const text = (f: FormData, name: string) => String(f.get(name) ?? '').trim();

function authBody(kind: AuthKind, header: string, secret: string): Body {
  if (kind === 'none') return { kind };
  if (kind === 'bearer' || kind === 'basic' || kind === 'api_key') return { kind, secret };
  return header ? { kind, secret, header } : { kind, secret };
}

/** The create body, or a problem to show. */
function createBody(spec: PresetSpec, f: FormData, kind: AuthKind): Body | string {
  const body: Body = { id: text(f, 'id'), display_name: text(f, 'display_name'), protocol: spec.protocol };
  if (spec.preset) body['preset'] = spec.preset;
  if (spec.regionOnly) {
    body['region'] = text(f, 'region');
    return body;
  }
  const base = text(f, 'base_url');
  if (base) body['base_url'] = base;
  const urlProblem = baseUrlProblem(spec, base);
  if (urlProblem) return urlProblem;
  const version = text(f, 'api_version');
  if (version) body['api_version'] = version;
  const secret = text(f, 'secret');
  if (kind !== 'none' && !SECRET_REF.test(secret)) return SECRET_PROBLEM;
  body['auth'] = authBody(kind, text(f, 'header'), secret);
  body['allow_private_network'] = f.get('allow_private_network') === 'on';
  return body;
}

/** The changed fields only, or a problem to show. */
function patchBody(c: Connection, spec: PresetSpec, f: FormData, kind: AuthKind): Body | string {
  const body: Body = {};
  const name = text(f, 'display_name');
  if (name !== c.display_name) body['display_name'] = name;
  const fields = spec.regionOnly ? (['region'] as const) : (['base_url', 'api_version'] as const);
  for (const field of fields) {
    if (field === 'api_version' && !spec.apiVersion && !c.api_version) continue;
    const v = text(f, field);
    if (v !== (c[field] ?? '')) body[field] = v === '' ? null : v;
  }
  const urlProblem = 'base_url' in body ? baseUrlProblem(spec, text(f, 'base_url')) : '';
  if (urlProblem) return urlProblem;
  if (!spec.regionOnly) {
    const header = text(f, 'header');
    const secret = text(f, 'secret');
    const headerChanged = kind === 'api_key_header' && header !== (c.auth.header ?? '');
    if (secret || kind !== c.auth.kind || headerChanged) {
      const ref = secret || c.auth.secret?.ref || '';
      if (kind !== 'none' && !SECRET_REF.test(ref)) return SECRET_PROBLEM;
      body['auth'] = authBody(kind, header, ref);
    }
    const priv = f.get('allow_private_network') === 'on';
    if (priv !== c.allow_private_network) body['allow_private_network'] = priv;
  }
  return Object.keys(body).length > 0 ? body : 'Nothing to save: no field changed.';
}

const SECRET_PROBLEM =
  'The key needs a reference, not the key itself: env:MW_CONN_<NAME>, or file: and a path inside the server’s connections directory.';

export function ConnectionForm({
  existing,
  onDone,
  onCancel,
}: {
  existing?: Connection;
  onDone: (c: Connection) => void;
  onCancel?: () => void;
}) {
  const [presetId, setPresetId] = useState<PresetId>(existing ? presetOf(existing).id : 'openai');
  const spec = presetById(presetId);
  const [kind, setKind] = useState<AuthKind>(existing?.auth.kind ?? spec.defaultAuth);
  const [problem, setProblem] = useState('');
  const [state, run] = useAction(
    (body: Body) =>
      existing
        ? request<Connection>(`/admin/connections/${encodeURIComponent(existing.id)}`, { method: 'PATCH', body })
        : request<Connection>('/admin/connections', { method: 'POST', body }),
    onDone,
  );
  const formId = existing ? `conn-edit-${existing.id}` : 'conn-new';
  const current = existing?.auth.secret ?? null;

  const choose = (id: PresetId) => {
    const next = presetById(id);
    setPresetId(id);
    setKind(next.defaultAuth);
    setProblem('');
  };

  const submit = (form: HTMLFormElement) => {
    const f = new FormData(form);
    const body = existing ? patchBody(existing, spec, f, kind) : createBody(spec, f, kind);
    if (typeof body === 'string') {
      setProblem(body);
      return;
    }
    setProblem('');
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
      {existing ? (
        <p class="small">
          {spec.label} connection <code>{existing.id}</code>. The provider and ID are fixed once created.
        </p>
      ) : (
        <>
          <label class="field">
            <span>Provider</span>
            <select
              name="preset"
              value={presetId}
              onChange={(e) => choose(e.currentTarget.value as PresetId)}
              aria-describedby={`${formId}-hint`}
            >
              {PRESETS.map((p) => (
                <option key={p.id} value={p.id}>
                  {p.label}
                </option>
              ))}
            </select>
            <small id={`${formId}-hint`}>{spec.hint}</small>
          </label>
          <label class="field">
            <span>Connection ID</span>
            <input
              name="id"
              required
              pattern="[a-z][a-z0-9\-]{1,39}"
              autocomplete="off"
              spellcheck={false}
              {...fieldProps(fieldError(state, 'id'), `${formId}-id-error`, `${formId}-id-help`)}
            />
            <small id={`${formId}-id-help`}>
              Lowercase letters, digits and hyphens. Resources name the connection by this ID.
            </small>
            <FieldError id={`${formId}-id-error`} message={fieldError(state, 'id')} />
          </label>
        </>
      )}
      <label class="field">
        <span>Name</span>
        <input name="display_name" required maxLength={200} autocomplete="off" defaultValue={existing?.display_name ?? ''} />
      </label>
      {/* Keyed by preset so a new choice starts from that preset's defaults. */}
      <div key={presetId} class="form">
        {spec.regionOnly ? (
          <label class="field">
            <span>Region</span>
            <input
              name="region"
              required
              autocomplete="off"
              spellcheck={false}
              placeholder="us-west-2"
              defaultValue={existing?.region ?? ''}
            />
          </label>
        ) : (
          <EndpointFields spec={spec} existing={existing} formId={formId} />
        )}
        {!spec.regionOnly && (
          <fieldset class="field">
            <legend>Key</legend>
            {spec.auth.length > 1 ? (
              <label class="field">
                <span>How the key is sent</span>
                <select name="auth_kind" value={kind} onChange={(e) => setKind(e.currentTarget.value as AuthKind)}>
                  {spec.auth.map((k) => (
                    <option key={k} value={k}>
                      {AUTH_LABELS[k]}
                    </option>
                  ))}
                </select>
              </label>
            ) : (
              <p class="small">{AUTH_LABELS[kind]}</p>
            )}
            {kind === 'api_key_header' && (
              <label class="field">
                <span>Header name</span>
                <input
                  name="header"
                  required={!spec.defaultHeader}
                  autocomplete="off"
                  spellcheck={false}
                  placeholder={spec.defaultHeader ?? 'x-api-key'}
                  defaultValue={existing?.auth.header ?? ''}
                />
                <small>Lowercase. {spec.defaultHeader ? `Leave empty for ${spec.defaultHeader}.` : 'Required.'}</small>
              </label>
            )}
            {kind !== 'none' && (
              <label class="field">
                <span>Key reference{current ? ' (optional)' : ''}</span>
                <input
                  name="secret"
                  autocomplete="off"
                  spellcheck={false}
                  placeholder="env:MW_CONN_NAME"
                  required={!current}
                  aria-describedby={spec.keyNote ? `${formId}-key-note` : undefined}
                />
                <small>
                  Where the server reads the key, never the key itself: an <code>env:MW_CONN_&lt;NAME&gt;</code> variable, or{' '}
                  <code>file:</code> and a path inside the connections directory set in the server’s config (
                  <code>connection_secrets_dir</code>). Other environment variables and paths are refused.
                  {current && (
                    <>
                      {' '}
                      Current: <code>{current.ref}</code> ({current.set ? 'resolves' : 'does not resolve'}). Leave empty to keep
                      it.
                    </>
                  )}
                </small>
              </label>
            )}
            {kind !== 'none' && spec.keyNote && (
              <p id={`${formId}-key-note`} class="small">
                {spec.keyNote}
              </p>
            )}
          </fieldset>
        )}
      </div>
      {problem && (
        <p id={`${formId}-problem`} class="field-error" role="alert">
          {problem}
        </p>
      )}
      <ActionStatus state={state} inline={existing ? [] : ['id']} pending="Saving" />
      <div class="form-actions">
        <SubmitButton busy={state.status === 'pending'}>{existing ? 'Save changes' : 'Add connection'}</SubmitButton>
        {onCancel && (
          <button type="button" class="button" onClick={onCancel}>
            Cancel
          </button>
        )}
      </div>
    </form>
  );
}

function EndpointFields({ spec, existing, formId }: { spec: PresetSpec; existing: Connection | undefined; formId: string }) {
  const showVersion = spec.apiVersion || Boolean(existing?.api_version);
  return (
    <>
      <label class="field">
        <span>Base URL{spec.defaultBaseUrl ? ' (optional)' : ''}</span>
        <input
          name="base_url"
          type="url"
          required={!spec.defaultBaseUrl}
          autocomplete="off"
          spellcheck={false}
          placeholder={spec.defaultBaseUrl ?? spec.baseUrlShape ?? spec.urlPlaceholder ?? 'https://llm.example.com/v1'}
          defaultValue={existing?.base_url ?? ''}
        />
        <small>
          {spec.defaultBaseUrl ? `Leave empty for ${spec.defaultBaseUrl}. ` : ''}
          {spec.baseUrlShape && (
            <>
              Must name the project and location: <code>{spec.baseUrlShape}</code> (<code>v1beta1</code> also works), with
              lowercase IDs.{' '}
            </>
          )}
          {spec.schemeNote ?? 'Must be https unless private network access is on.'}
        </small>
      </label>
      {showVersion && (
        <label class="field">
          <span>API version (optional)</span>
          <input
            name="api_version"
            autocomplete="off"
            spellcheck={false}
            placeholder={spec.defaultApiVersion ?? '2024-10-21'}
            defaultValue={existing?.api_version ?? ''}
            aria-describedby={`${formId}-version`}
          />
          {spec.protocol === 'anthropic' ? (
            <small id={`${formId}-version`}>
              Sent as the <code>anthropic-version</code> header. Leave empty for {spec.defaultApiVersion ?? '2023-06-01'}.
            </small>
          ) : spec.protocol === 'azure_ai_search' ? (
            <small id={`${formId}-version`}>
              Sent as <code>api-version</code> on search requests. Leave empty for {spec.defaultApiVersion}. Use a dated search
              API version supported by the service.
            </small>
          ) : (
            <small id={`${formId}-version`}>
              A URL with <code>/openai/deployments/</code> needs a dated version such as 2024-10-21. A URL ending in{' '}
              <code>/openai/v1</code> takes none, <code>v1</code> or <code>preview</code>.
            </small>
          )}
        </label>
      )}
      <label class="check">
        <input
          type="checkbox"
          name="allow_private_network"
          defaultChecked={existing ? existing.allow_private_network : Boolean(spec.allowPrivateNetwork)}
          aria-describedby={`${formId}-private`}
        />
        <span>Allow private network addresses</span>
      </label>
      <p id={`${formId}-private`} class="small">
        For servers on this machine or a private network, over http or https. Link-local and cloud metadata addresses are always
        refused.{' '}
        {spec.protocol === 'azure_ai_search' || spec.protocol === 'bedrock_kb' || spec.protocol === 'vertex_ai_search'
          ? 'Managed search resources need a reviewed per-query cost bound. Account for hosting, indexing and storage costs separately.'
          : spec.protocol === 'openai_compatible'
            ? 'Models on a private connection without a key may be unpriced; a key or a public address means they need pricing.'
            : 'Models on this provider always need pricing.'}
      </p>
    </>
  );
}
