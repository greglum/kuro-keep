/**
 * Scoped operator access tokens (`kko_...`): mint short-lived bearer credentials for
 * `kurokeep-ops`, show the secret once on creation, and list/revoke issued tokens.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { CreatedOperatorToken, OperatorScope, OperatorToken } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { CopyButton, InlineConfirm, SubmitButton, Time } from '../components/Controls.tsx';
import { useCursorPager } from '../components/CursorPager.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show, useFieldFeedback } from '../components/State.tsx';
import {
  buildOperatorTokenBody,
  OPERATOR_SCOPES,
  operatorTokenStatus,
  TTL_PRESETS,
} from './operatorTokenBody.ts';

interface OperatorTokenPage {
  items: OperatorToken[];
  next_cursor?: string | null;
}

export function OperatorTokensView() {
  const [name, setName] = useState('');
  const [scopes, setScopes] = useState<OperatorScope[]>(['admin.read']);
  const [ttlHours, setTtlHours] = useState(8);
  const [revealed, setRevealed] = useState<CreatedOperatorToken | null>(null);
  const nameInputRef = useRef<HTMLInputElement>(null);
  const revokeNoticeRef = useRef<HTMLParagraphElement>(null);
  const { cursor, firstPage, resetPaging, pager } = useCursorPager();

  const built = buildOperatorTokenBody({ name, scopes, ttlHours });

  const [list, reload] = useLoad(`operator-tokens:${cursor ?? ''}`, (signal) =>
    request<OperatorTokenPage>('/admin/operator-tokens', {
      signal,
      query: { limit: 50, ...(cursor ? { cursor } : {}) },
    }),
  );

  const [createState, createToken, resetCreate] = useAction(
    (body: { name: string; scopes: OperatorScope[]; ttl_hours: number }) =>
      request<CreatedOperatorToken>('/admin/operator-tokens', { method: 'POST', body }).then((r) => {
        setRevealed(r.data);
        setName('');
        return r;
      }),
    () => {
      resetPaging();
      reload();
    },
  );

  const [revokeState, revokeToken] = useAction(
    (id: string) => request<{ id: string; revoked: boolean }>(`/admin/operator-tokens/${encodeURIComponent(id)}/revoke`, { method: 'POST' }),
    reload,
  );

  useEffect(() => {
    if (revokeState.status === 'ok') {
      revokeNoticeRef.current?.focus({ preventScroll: true });
    }
  }, [revokeState.status]);

  const fields = useFieldFeedback(createState);
  const toggleScope = (scope: OperatorScope, checked: boolean) => {
    setScopes((prev) => (checked ? (prev.includes(scope) ? prev : [...prev, scope]) : prev.filter((s) => s !== scope)));
  };

  const safeLoginCmd = `kurokeep-ops env add prod --endpoint ${location.origin}\nkurokeep-ops auth login --env prod`;
  const scopesEmpty = scopes.length === 0;
  const scopesHintId = scopesEmpty ? 'operator-token-scopes-hint' : undefined;

  return (
    <>
      <Section title="Mint operator token" id="operator-token-form">
        <form
          class="form"
          onSubmit={(e) => {
            e.preventDefault();
            if (built.ok) void createToken(built.body);
          }}
          onChange={() => {
            if (createState.status !== 'pending') resetCreate();
          }}
        >
          <p class="small">
            Tokens authenticate CLI and automation clients on the management origin using least-privilege scopes.
          </p>
          <div class="form-grid-2">
            <label class="field">
              <span>Name</span>
              <input
                {...fields.props('name')}
                ref={nameInputRef}
                type="text"
                maxLength={80}
                placeholder="CI release publisher or laptop CLI"
                value={name}
                onInput={(e) => setName(e.currentTarget.value)}
                required
              />
              {fields.error('name')}
            </label>
            <label class="field">
              <span>Expires in</span>
              <select
                {...fields.props('ttl_hours')}
                value={String(ttlHours)}
                onChange={(e) => setTtlHours(Number(e.currentTarget.value))}
              >
                {TTL_PRESETS.map((p) => (
                  <option key={p.hours} value={String(p.hours)}>
                    {p.label}
                  </option>
                ))}
              </select>
              {fields.error('ttl_hours')}
            </label>
          </div>
          <fieldset {...fields.props('scopes', scopesHintId)} class="field">
            <legend>Scopes</legend>
            <div class="check-group">
              {OPERATOR_SCOPES.map((s) => (
                <label class="check" key={s.value}>
                  <input
                    type="checkbox"
                    checked={scopes.includes(s.value)}
                    onChange={(e) => toggleScope(s.value, e.currentTarget.checked)}
                  />
                  <span>{s.label}</span>
                </label>
              ))}
            </div>
            {scopesEmpty && (
              <p id="operator-token-scopes-hint" class="small" role="status">
                Select at least one scope.
              </p>
            )}
            {fields.error('scopes')}
          </fieldset>
          {!built.ok && !scopesEmpty && name.trim() !== '' && (
            <p class="small" role="status">{built.error}</p>
          )}
          <div class="form-actions">
            <SubmitButton busy={createState.status === 'pending'} disabled={!built.ok}>
              Mint token
            </SubmitButton>
          </div>
          <ActionStatus
            state={createState}
            inline={['name', 'scopes', 'ttl_hours']}
            pending="Minting token"
            success={() => <p>Minted operator token.</p>}
          />
        </form>
        {revealed && (
          <div class="notice notice-ok" role="region" aria-label="Minted operator token secret">
            <p class="notice-title">Copy this token now. It is shown only once.</p>
            <p>
              <code>{revealed.token}</code> <CopyButton text={revealed.token} label="Copy token" />{' '}
              <button
                type="button"
                class="button button-small button-quiet"
                onClick={() => {
                  setRevealed(null);
                  nameInputRef.current?.focus({ preventScroll: true });
                }}
              >
                Dismiss
              </button>
            </p>
            <p class="small">
              Add the host profile and sign in with kurokeep-ops at the hidden prompt (use{' '}
              <code>--token-stdin</code> for piped automation):{' '}
              <CopyButton text={safeLoginCmd} label="Copy login command" />
            </p>
            <pre class="code-block">{safeLoginCmd}</pre>
          </div>
        )}
      </Section>

      <Section title="Operator tokens" panel={false}>
        <ActionStatus
          state={revokeState}
          pending="Revoking token"
          success={() => (
            <p ref={revokeNoticeRef} tabIndex={-1}>
              Token revoked.
            </p>
          )}
        />
        <Show load={list} label="Loading operator tokens" retry={reload}>
          {(page) => (
            <>
              {page.items.length === 0 ? (
                <Empty>
                  <p>
                    {firstPage
                      ? 'No operator tokens have been minted yet.'
                      : 'No operator tokens on this page.'}
                  </p>
                </Empty>
              ) : (
                <DataTable
                  label="Operator tokens table"
                  rows={page.items}
                  rowKey={(t) => t.id}
                  columns={[
                    {
                      label: 'Name',
                      head: true,
                      wrap: true,
                      cell: (t) => t.name,
                    },
                    {
                      label: 'Prefix',
                      cell: (t) => <code>{t.token_prefix}</code>,
                    },
                    {
                      label: 'Scopes',
                      wrap: true,
                      cell: (t) => t.scopes.join(', '),
                    },
                    {
                      label: 'Expires',
                      cell: (t) => <Time value={t.expires_at} />,
                    },
                    {
                      label: 'Last used',
                      cell: (t) => (t.last_used_at ? <Time value={t.last_used_at} /> : <span class="dim">Never</span>),
                    },
                    {
                      label: 'Status',
                      cell: (t) => {
                        const status = operatorTokenStatus(t);
                        const cls = status === 'Active' ? 'badge badge-ok' : 'badge';
                        return <span class={cls}>{status}</span>;
                      },
                    },
                    {
                      label: 'Actions',
                      actions: true,
                      hiddenLabel: true,
                      cell: (t) =>
                        t.revoked_at ? null : (
                          <span class="actions">
                            <InlineConfirm
                              label={
                                <>
                                  Revoke<span class="visually-hidden"> {t.name}</span>
                                </>
                              }
                              confirm="Revoke token"
                              busy={revokeState.status === 'pending'}
                              onConfirm={() => void revokeToken(t.id)}
                            >
                              Calls using {t.token_prefix} stop immediately.
                            </InlineConfirm>
                          </span>
                        ),
                    },
                  ]}
                />
              )}
              {pager(page.next_cursor, reload)}
            </>
          )}
        </Show>
      </Section>
    </>
  );
}
