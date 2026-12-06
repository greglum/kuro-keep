/**
 * Virtual API key management: issue scoped `kkp_...` tokens for `/v1/*` (OpenAI and Anthropic)
 * and `/mcp` gateway routes, show the plaintext token once on creation, and revoke active keys cleanly.
 */
import { Fragment } from 'preact';
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { dollars, manyIssuers, personLabel } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { ApiKey, CreatedApiKey } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { CopyButton, InlineConfirm, SubmitButton, Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show, useFieldFeedback } from '../components/State.tsx';
import { apiKeyStatus, buildApiKeyBody } from './apiKeyBody.ts';
import type { Options } from './GrantForm.tsx';

function ownerLabel(key: ApiKey, options: Options, many: boolean): string {
  const person = options.principals.find((p) => p.id === key.principal_id);
  if (person) return personLabel(person, many);
  if (key.principal_display_name && key.principal_subject) {
    return `${key.principal_subject} · ${key.principal_display_name}`;
  }
  return key.principal_subject ?? key.principal_id;
}

function limitsLabel(key: ApiKey): string {
  const parts: string[] = [];
  if (key.rpm_limit != null) parts.push(`${key.rpm_limit} rpm`);
  if (key.tpm_limit != null) parts.push(`${key.tpm_limit} tpm`);
  if (key.monthly_budget_micros != null) parts.push(`${dollars(key.monthly_budget_micros)}/mo`);
  return parts.length > 0 ? parts.join(' · ') : 'App budget';
}

function jsonArg(value: unknown): string {
  return JSON.stringify(value).replaceAll("'", "'\\''");
}

const MCP_SCOPES = new Set([
  'model.generate',
  'model.embed',
  'sql.query',
  'search.query',
  'vector.search',
  'mcp.call',
]);

function buildQuickstartSnippets(origin: string, token: string, scopes: string[]) {
  const canGenerate = scopes.includes('model.generate');
  const canDiscover = canGenerate || scopes.includes('model.embed');
  const canMcp = scopes.some((s) => MCP_SCOPES.has(s));
  const out = [];
  if (canDiscover) {
    out.push({
      id: 'models',
      label: 'List models available to this key',
      copyLabel: 'Copy list models command',
      cmd: `curl ${origin}/v1/models \\\n  -H "Authorization: Bearer ${token}"`,
    });
  }
  if (canGenerate) {
    const model = '<model-id>';
    out.push(
      {
        id: 'chat',
        label: 'OpenAI Chat',
        copyLabel: 'Copy Chat command',
        cmd: `curl ${origin}/v1/chat/completions \\\n  -H "Authorization: Bearer ${token}" \\\n  -H "Content-Type: application/json" \\\n  -d '${jsonArg({ model, messages: [{ role: 'user', content: 'Hello' }] })}'`,
      },
      {
        id: 'responses',
        label: 'OpenAI Responses',
        copyLabel: 'Copy Responses command',
        cmd: `curl ${origin}/v1/responses \\\n  -H "Authorization: Bearer ${token}" \\\n  -H "Content-Type: application/json" \\\n  -d '${jsonArg({ model, input: 'Hello' })}'`,
      },
      {
        id: 'anthropic',
        label: 'Anthropic Messages',
        copyLabel: 'Copy Anthropic command',
        cmd: `curl ${origin}/v1/messages \\\n  -H "x-api-key: ${token}" \\\n  -H "anthropic-version: 2023-06-01" \\\n  -H "Content-Type: application/json" \\\n  -d '${jsonArg({ model, max_tokens: 256, messages: [{ role: 'user', content: 'Hello' }] })}'`,
      },
    );
  }
  if (canMcp) {
    out.push({
      id: 'mcp',
      label: 'MCP endpoint',
      copyLabel: 'Copy MCP command',
      cmd: `curl ${origin}/mcp \\\n  -H "Authorization: Bearer ${token}" \\\n  -H "Content-Type: application/json" \\\n  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'`,
    });
  }
  return out;
}

export function ApiKeysView({ options }: { options: Options }) {
  const [name, setName] = useState('');
  const [appId, setAppId] = useState(options.apps[0]?.id ?? '');
  const [principalId, setPrincipalId] = useState(options.principals[0]?.id ?? '');
  const [generate, setGenerate] = useState(true);
  const [embed, setEmbed] = useState(true);
  const [sqlQuery, setSqlQuery] = useState(false);
  const [searchQuery, setSearchQuery] = useState(false);
  const [vectorSearch, setVectorSearch] = useState(false);
  const [mcpCall, setMcpCall] = useState(false);
  const [rpm, setRpm] = useState('');
  const [tpm, setTpm] = useState('');
  const [monthlyUsd, setMonthlyUsd] = useState('');
  const [expiresDays, setExpiresDays] = useState('');
  const [revealed, setRevealed] = useState<CreatedApiKey | null>(null);
  const [showRevoked, setShowRevoked] = useState(false);

  const many = manyIssuers(options.principals);
  const built = buildApiKeyBody({
    name,
    app_id: appId,
    principal_id: principalId,
    generate,
    embed,
    sqlQuery,
    searchQuery,
    vectorSearch,
    mcpCall,
    rpm,
    tpm,
    monthlyUsd,
    expiresDays,
  });

  const [list, reload] = useLoad(`api-keys-${showRevoked ? 'all' : 'active'}`, (signal) =>
    request<{ items: ApiKey[] }>('/admin/api-keys', {
      signal,
      query: { limit: 200, include_revoked: showRevoked ? 'true' : 'false' },
    }),
  );

  const [createState, createKey, resetCreate] = useAction(
    (body: Record<string, unknown>) =>
      request<CreatedApiKey>('/admin/api-keys', { method: 'POST', body }).then((r) => {
        setRevealed(r.data);
        setName('');
        return r;
      }),
    reload,
  );

  const [revokeState, revokeKey] = useAction(
    (id: string) => request<ApiKey>(`/admin/api-keys/${encodeURIComponent(id)}/revoke`, { method: 'POST' }),
    reload,
  );

  const fields = useFieldFeedback(createState);
  const snippets = revealed
    ? buildQuickstartSnippets(location.origin, revealed.token, revealed.scopes)
    : [];

  return (
    <>
      <Section title="Create API key" id="api-key-form">
        <form
          class="form"
          onSubmit={(e) => {
            e.preventDefault();
            if (built.ok) void createKey(built.body);
          }}
          onChange={() => {
            if (createState.status !== 'pending') resetCreate();
          }}
        >
          <p class="small">
            Keys authenticate OpenAI-compatible (<code>/v1/chat/completions</code>, <code>/v1/responses</code>), Anthropic
            Messages (<code>/v1/messages</code>), and MCP (<code>/mcp</code>) requests for the chosen person and app.
            Three-way grants still apply on top of the key scopes.
          </p>
          <div class="form-grid">
            <label class="field">
              <span>Name</span>
              <input
                {...fields.props('name')}
                type="text"
                maxLength={80}
                placeholder="CI runner or SDK client"
                value={name}
                onInput={(e) => setName(e.currentTarget.value)}
                required
              />
              {fields.error('name')}
            </label>
            <label class="field">
              <span>App</span>
              <select {...fields.props('app_id')} value={appId} onChange={(e) => setAppId(e.currentTarget.value)} required>
                <option value="">Choose an app</option>
                {options.apps.map((a) => (
                  <option key={a.id} value={a.id}>
                    {a.display_name} ({a.id})
                  </option>
                ))}
              </select>
              {fields.error('app_id')}
            </label>
            <label class="field">
              <span>Person</span>
              <select {...fields.props('principal_id')} value={principalId} onChange={(e) => setPrincipalId(e.currentTarget.value)} required>
                <option value="">Choose a person</option>
                {options.principals.map((p) => (
                  <option key={p.id} value={p.id}>
                    {personLabel(p, many)}
                  </option>
                ))}
              </select>
              {fields.error('principal_id')}
            </label>
          </div>
          <fieldset {...fields.props('scopes')} class="field">
            <legend>Scopes</legend>
            <div class="check-group">
              <label class="check">
                <input type="checkbox" checked={generate} onChange={(e) => setGenerate(e.currentTarget.checked)} />
                <span>model.generate</span>
              </label>
              <label class="check">
                <input type="checkbox" checked={embed} onChange={(e) => setEmbed(e.currentTarget.checked)} />
                <span>model.embed</span>
              </label>
              <label class="check">
                <input type="checkbox" checked={sqlQuery} onChange={(e) => setSqlQuery(e.currentTarget.checked)} />
                <span>sql.query</span>
              </label>
              <label class="check">
                <input
                  type="checkbox"
                  checked={searchQuery}
                  onChange={(e) => setSearchQuery(e.currentTarget.checked)}
                />
                <span>search.query</span>
              </label>
              <label class="check">
                <input
                  type="checkbox"
                  checked={vectorSearch}
                  onChange={(e) => setVectorSearch(e.currentTarget.checked)}
                />
                <span>vector.search</span>
              </label>
              <label class="check">
                <input type="checkbox" checked={mcpCall} onChange={(e) => setMcpCall(e.currentTarget.checked)} />
                <span>mcp.call</span>
              </label>
            </div>
            {fields.error('scopes')}
          </fieldset>
          <div class="form-grid-2">
            <label class="field">
              <span>RPM limit (optional)</span>
              <input
                {...fields.props('rpm_limit')}
                type="number"
                min={1}
                max={100000}
                placeholder="Unbounded"
                value={rpm}
                onInput={(e) => setRpm(e.currentTarget.value)}
              />
              {fields.error('rpm_limit')}
            </label>
            <label class="field">
              <span>TPM limit (optional)</span>
              <input
                {...fields.props('tpm_limit')}
                type="number"
                min={1}
                max={100000000}
                placeholder="Unbounded"
                value={tpm}
                onInput={(e) => setTpm(e.currentTarget.value)}
              />
              {fields.error('tpm_limit')}
            </label>
            <label class="field">
              <span>Monthly budget USD (optional)</span>
              <input
                {...fields.props('monthly_budget_micros')}
                type="number"
                min={0}
                max={1000000}
                step="0.01"
                placeholder="App budget"
                value={monthlyUsd}
                onInput={(e) => setMonthlyUsd(e.currentTarget.value)}
              />
              {fields.error('monthly_budget_micros')}
            </label>
            <label class="field">
              <span>Expires in days (optional)</span>
              <input
                {...fields.props('expires_in_days')}
                type="number"
                min={1}
                max={3650}
                placeholder="No expiry"
                value={expiresDays}
                onInput={(e) => setExpiresDays(e.currentTarget.value)}
              />
              {fields.error('expires_in_days')}
            </label>
          </div>
          {!built.ok && name.trim() !== '' && <p class="small">{built.error}</p>}
          <div class="form-actions">
            <SubmitButton busy={createState.status === 'pending'} disabled={!built.ok}>
              Create key
            </SubmitButton>
          </div>
          <ActionStatus state={createState} inline={['name', 'app_id', 'principal_id', 'rpm_limit', 'tpm_limit', 'monthly_budget_micros', 'expires_in_days', 'scopes']} pending="Creating key" success={() => <p>Created API key.</p>} />
        </form>
        {revealed && (
          <div class="notice notice-ok" role="region" aria-label="Created API key token">
            <p class="notice-title">Copy this key now. It is shown only once.</p>
            <p>
              <code>{revealed.token}</code> <CopyButton text={revealed.token} label="Copy key" />{' '}
              <button type="button" class="button button-small button-quiet" onClick={() => setRevealed(null)}>
                Dismiss
              </button>
            </p>
            {snippets.map((s) => (
              <Fragment key={s.id}>
                <p class="small">
                  {s.label}: <CopyButton text={s.cmd} label={s.copyLabel} />
                </p>
                <pre class="code-block">{s.cmd}</pre>
                {s.id === 'models' && revealed.scopes.includes('model.generate') && (
                  <p class="small">
                    Replace <code>{'<model-id>'}</code> below with an ID from this list that has{' '}
                    <code>model.generate</code>.
                  </p>
                )}
              </Fragment>
            ))}
          </div>
        )}
      </Section>

      <Section
        title="Issued keys"
        panel={false}
        aside={
          <label class="check small">
            <input type="checkbox" checked={showRevoked} onChange={(e) => setShowRevoked(e.currentTarget.checked)} />
            <span>Show revoked</span>
          </label>
        }
      >
        <ActionStatus state={revokeState} pending="Revoking key" />
        <Show load={list} label="Loading API keys" retry={reload}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No API keys have been issued yet.</p>
              </Empty>
            ) : (
              <>
                {page.items.length >= 200 && <p class="small dim">Showing the first 200 API keys (the endpoint limit).</p>}
                <DataTable
                  label="API keys table"
                  rows={page.items}
                  rowKey={(k) => k.id}
                  columns={[
                    {
                      label: 'Name',
                      head: true,
                      wrap: true,
                      cell: (k) => (
                        <>
                          {k.name}{' '}
                          <code>{k.key_prefix}</code>
                        </>
                      ),
                    },
                    {
                      label: 'App',
                      cell: (k) => k.app_id,
                    },
                    {
                      label: 'Person',
                      wrap: true,
                      cell: (k) => ownerLabel(k, options, many),
                    },
                    {
                      label: 'Scopes',
                      cell: (k) => k.scopes.join(', '),
                    },
                    {
                      label: 'Limits',
                      cell: (k) => limitsLabel(k),
                    },
                    {
                      label: 'Last used',
                      cell: (k) => (k.last_used_at ? <Time value={k.last_used_at} /> : <span class="dim">Never</span>),
                    },
                    {
                      label: 'Status',
                      cell: (k) => {
                        const status = apiKeyStatus(k);
                        const cls = status === 'Active' ? 'badge badge-ok' : 'badge';
                        return <span class={cls}>{status}</span>;
                      },
                    },
                    {
                      label: 'Actions',
                      actions: true,
                      hiddenLabel: true,
                      cell: (k) =>
                        k.revoked_at ? null : (
                          <span class="actions">
                            <InlineConfirm
                              label={
                                <>
                                  Revoke<span class="visually-hidden"> {k.name}</span>
                                </>
                              }
                              confirm="Revoke key"
                              busy={revokeState.status === 'pending'}
                              onConfirm={() => void revokeKey(k.id)}
                            >
                              Calls using {k.key_prefix} stop immediately.
                            </InlineConfirm>
                          </span>
                        ),
                    },
                  ]}
                />
              </>
            )
          }
        </Show>
      </Section>
    </>
  );
}
