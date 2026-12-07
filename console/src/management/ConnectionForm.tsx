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
import { ActionStatus, useFieldFeedback } from '../components/State.tsx';
import { AUTH_LABELS, PRESETS, presetById, presetOf, type PresetId, type PresetSpec } from './connectionPresets.ts';
import { createBody, patchBody, type Body } from './connectionBody.ts';
import { FormActions } from '../components/Controls.tsx';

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

  const fields = useFieldFeedback(state, { id: `${formId}-id-error` });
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
              {...fields.props('id', `${formId}-id-help`)}
            />
            <small id={`${formId}-id-help`}>
              Lowercase letters, digits and hyphens. Resources name the connection by this ID.
            </small>
            {fields.error('id')}
          </label>
        </>
      )}
      <label class="field">
        <span>Name</span>
        <input {...fields.props('display_name')} name="display_name" required maxLength={200} autocomplete="off" defaultValue={existing?.display_name ?? ''} />
        {fields.error('display_name')}
      </label>
      {/* Keyed by preset so a new choice starts from that preset's defaults. */}
      <div key={presetId} class="form">
        {spec.regionEndpoint ? (
          <RegionEndpointFields spec={spec} existing={existing} formId={formId} />
        ) : (
          <EndpointFields spec={spec} existing={existing} formId={formId} />
        )}
        {!spec.regionEndpoint && (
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
                  placeholder="env:KUROKEEP_CONN_NAME"
                  required={!current}
                  aria-describedby={spec.keyNote ? `${formId}-key-note` : undefined}
                />
                <small>
                  Where the server reads the key: <code>env:KUROKEEP_CONN_&lt;NAME&gt;</code> (or <code>env:MW_CONN_*</code>) or a <code>file:</code> path in its connections directory.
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
      <ActionStatus state={state} inline={existing ? ['display_name'] : ['id', 'display_name']} pending="Saving" />
      <FormActions busy={state.status === 'pending'} onCancel={onCancel}>
        {existing ? 'Save changes' : 'Add connection'}
      </FormActions>
    </form>
  );
}

function RegionEndpointFields({ spec, existing, formId }: { spec: PresetSpec; existing: Connection | undefined; formId: string }) {
  const [baseUrl, setBaseUrl] = useState(existing?.base_url ?? '');
  const [allowPrivate, setAllowPrivate] = useState(
    Boolean(existing?.base_url?.trim()) && Boolean(existing?.allow_private_network),
  );
  const hasBaseUrl = baseUrl.trim().length > 0;
  return (
    <>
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
      {spec.regionEndpoint === 'optional_override' && (
        <>
          <label class="field">
            <span>Base URL (optional)</span>
            <input
              name="base_url"
              type="url"
              autocomplete="off"
              spellcheck={false}
              placeholder={spec.urlPlaceholder ?? 'https://bedrock-agent-runtime.us-west-2.amazonaws.com'}
              aria-describedby={`${formId}-base-url-help`}
              value={baseUrl}
              onInput={(e) => {
                const next = e.currentTarget.value;
                setBaseUrl(next);
                if (!next.trim()) setAllowPrivate(false);
              }}
            />
            <small id={`${formId}-base-url-help`}>
              Leave empty for the default regional endpoint. Must use https with no path or port, matching{' '}
              <code>bedrock-agent-runtime[-fips].&#123;region&#125;.amazonaws.com</code> or{' '}
              <code>vpce-&#123;id&#125;.bedrock-agent-runtime.&#123;region&#125;.vpce.amazonaws.com</code> (loopback http
              requires dev fixture mode).
            </small>
          </label>
          <label class="check">
            <input
              type="checkbox"
              name="allow_private_network"
              checked={hasBaseUrl && allowPrivate}
              disabled={!hasBaseUrl}
              onChange={(e) => setAllowPrivate(e.currentTarget.checked)}
              aria-describedby={`${formId}-private`}
            />
            <span>Allow private network addresses</span>
          </label>
          <p id={`${formId}-private`} class="small">
            Available only when an endpoint override URL is set. Link-local and cloud metadata addresses are always refused.
          </p>
        </>
      )}
    </>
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
        refused.
      </p>
    </>
  );
}
