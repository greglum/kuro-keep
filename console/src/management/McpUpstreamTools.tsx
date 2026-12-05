/**
 * The tools of one MCP upstream, opened from its row: turn the upstream on or off, sync its tools
 * (`POST .../sync` pins each definition by SHA-256), approve or revoke each pinned tool, and
 * grant a tool to an app, a person, or a group. `/mcp` serves a tool only when the upstream is on,
 * the tool is approved for the hash it has now, and the app and the person (or one of their
 * groups) both hold a grant on it. Approving sends the hash and registration revision shown; each row shows the whole definition
 * that hash covers (`McpToolDefinition`). Tool text comes from the upstream and renders as plain
 * text only.
 */
import { useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { Section } from '../components/Page.tsx';
import { SubmitButton } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import type { McpUpstream } from './mcpUpstreamBody.ts';
import { McpToolDefinition } from './McpToolDefinition.tsx';

/** One row of `GET .../tools`. */
export interface McpPinnedTool {
  tool_name: string;
  title: string | null;
  description: string;
  input_schema_json: string;
  annotations_json: string | null;
  definition_sha256: string;
  upstream_updated_at: string;
  approved: boolean;
  approved_sha256: string | null;
  drifted: boolean;
  removed_upstream: boolean;
}

type GrantKind = 'app' | 'user' | 'group';
interface Grant {
  tool_name: string;
  app_id?: string;
  principal_id?: string;
  group_id?: string;
}
interface Grants {
  app_grants: Grant[];
  user_grants: Grant[];
  group_grants: Grant[];
}
interface SyncAnswer {
  sync: { added: number; changed: number; removed: number; unapproved: number };
}

const KINDS: { kind: GrantKind; label: string; list: keyof Grants; target: keyof Grant }[] = [
  { kind: 'app', label: 'App', list: 'app_grants', target: 'app_id' },
  { kind: 'user', label: 'Person', list: 'user_grants', target: 'principal_id' },
  { kind: 'group', label: 'Group', list: 'group_grants', target: 'group_id' },
];

const short = (hash: string) => hash.slice(0, 12);

function ToolState({ t }: { t: McpPinnedTool }) {
  if (t.removed_upstream) return <span class="badge badge-off">Removed upstream</span>;
  if (t.drifted) return <span class="badge badge-bad">Changed since approval</span>;
  return t.approved ? <span class="badge badge-ok">Approved</span> : <span class="badge">Not approved</span>;
}

export function McpUpstreamTools({ u, onChanged }: { u: McpUpstream; onChanged: () => void }) {
  const base = `/admin/mcp-upstreams/${encodeURIComponent(u.id)}`;
  const [tools, reloadTools] = useLoad(`mcp-tools:${u.id}:${u.updated_at}`, (signal) => requestAll<McpPinnedTool>(`${base}/tools`, { signal }));
  const [grants, reloadGrants] = useLoad(`mcp-grants:${u.id}`, (signal) => request<Grants>(`${base}/grants`, { signal }));
  const [toggle, runToggle] = useAction(
    () => request<McpUpstream>(base, { method: 'PATCH', body: { enabled: !u.enabled } }),
    onChanged,
  );
  const [sync, runSync] = useAction(() => request<SyncAnswer>(`${base}/sync`, { method: 'POST' }), () => {
    reloadTools();
    reloadGrants();
  });
  const [approval, runApproval] = useAction(
    (t: McpPinnedTool, approved: boolean) =>
      request<McpPinnedTool>(`${base}/tools/${encodeURIComponent(t.tool_name)}`, {
        method: 'PATCH',
        body: approved
          ? { approved, expected_sha256: t.definition_sha256, expected_upstream_updated_at: t.upstream_updated_at }
          : { approved },
      }),
    reloadTools,
  );
  const [change, runChange] = useAction(
    (method: 'POST' | 'DELETE', body: { kind: GrantKind; target_id: string; tool_name: string }) =>
      request<{ changed: number }>(`${base}/grants`, { method, body }),
    reloadGrants,
  );
  const [kind, setKind] = useState<GrantKind>('app');
  const pinned = tools.status === 'ok' ? tools.data.items : [];

  return (
    <Section title={`Tools of ${u.display_name}`}>
      <p class="small">{u.endpoint_url}</p>
      <p class="small">
        {u.enabled ? 'On: ' : 'Off: '}
        {u.enabled
          ? '/mcp serves the approved tools granted to an app and a person.'
          : '/mcp serves none of its tools.'}
      </p>
      <div class="actions">
        <button
          type="button"
          class="button button-small"
          aria-disabled={toggle.status === 'pending' || undefined}
          onClick={() => toggle.status !== 'pending' && void runToggle()}
        >
          {u.enabled ? 'Turn off' : 'Turn on'}
          <span class="visually-hidden"> {u.id}</span>
        </button>{' '}
        <button
          type="button"
          class="button button-small"
          aria-disabled={sync.status === 'pending' || undefined}
          onClick={() => sync.status !== 'pending' && void runSync()}
        >
          Sync tools<span class="visually-hidden"> of {u.id}</span>
        </button>
      </div>
      <ActionStatus state={toggle} pending="Saving" />
      <ActionStatus
        state={sync}
        pending={`Asking ${u.id} for its tools`}
        success={({ sync: s }) => (
          <p>
            Synced: {s.added} added, {s.changed} changed, {s.removed} removed, {s.unapproved} approvals cleared.
          </p>
        )}
      />
      <ActionStatus state={approval} pending="Saving approval" />
      {pinned.some((t) => t.upstream_updated_at !== u.updated_at) && (
        <button type="button" class="button button-small" onClick={onChanged}>
          Refresh upstream for approval
        </button>
      )}
      <Show load={tools} label="Loading tools" retry={reloadTools}>
        {(page) =>
          page.items.length === 0 ? (
            <Empty>
              <p>No tools pinned yet. Sync tools to read them from the upstream.</p>
            </Empty>
          ) : (
            <DataTable
              label={`Tools of ${u.id}`}
              rows={page.items}
              rowKey={(t) => t.tool_name}
              columns={[
                { label: 'Tool', head: true, wrap: true, cell: (t) => <code>{t.tool_name}</code> },
                { label: 'Description', wrap: true, cell: (t) => t.description || <span class="dim">None</span> },
                { label: 'Definition', wrap: true, cell: (t) => <McpToolDefinition t={t} /> },
                { label: 'State', cell: (t) => <ToolState t={t} /> },
                {
                  label: 'Hash',
                  cell: (t) => <code title={t.definition_sha256}>{short(t.definition_sha256)}</code>,
                },
                {
                  label: 'Actions',
                  actions: true,
                  hiddenLabel: true,
                  cell: (t) => {
                    const next = !t.approved;
                    if (next && t.removed_upstream) return null;
                    const unavailable =
                      approval.status === 'pending' || (next && t.upstream_updated_at !== u.updated_at);
                    return (
                      <button
                        type="button"
                        class="button button-small button-quiet"
                        aria-disabled={unavailable || undefined}
                        onClick={() => !unavailable && void runApproval(t, next)}
                      >
                        {next ? 'Approve' : 'Revoke'}
                        <span class="visually-hidden"> {t.tool_name}</span>
                      </button>
                    );
                  },
                },
              ]}
            />
          )
        }
      </Show>
      <h3>Grants</h3>
      <p class="small">A call needs an app grant and a person or group grant on the same tool.</p>
      {pinned.length > 0 && (
        <form
          class="form form-grid"
          onSubmit={(e) => {
            e.preventDefault();
            const f = new FormData(e.currentTarget);
            const body = { kind, target_id: String(f.get('target_id') ?? '').trim(), tool_name: String(f.get('tool_name')) };
            void runChange('POST', body);
          }}
        >
          <label class="field">
            <span>Grant to</span>
            <select value={kind} onChange={(e) => setKind(e.currentTarget.value as GrantKind)}>
              {KINDS.map((k) => (
                <option key={k.kind} value={k.kind}>
                  {k.label}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            <span>{kind === 'user' ? 'Principal ID' : kind === 'app' ? 'App ID' : 'Group ID'}</span>
            <input name="target_id" required autocomplete="off" spellcheck={false} />
          </label>
          <label class="field">
            <span>Tool</span>
            <select name="tool_name">
              {pinned.map((t) => (
                <option key={t.tool_name} value={t.tool_name}>
                  {t.tool_name}
                </option>
              ))}
            </select>
          </label>
          <div class="form-actions">
            <SubmitButton busy={change.status === 'pending'}>Add grant</SubmitButton>
          </div>
        </form>
      )}
      <ActionStatus state={change} pending="Saving grant" />
      <Show load={grants} label="Loading grants" retry={reloadGrants}>
        {(g) => {
          const rows = KINDS.flatMap((k) =>
            g[k.list].map((grant) => ({ ...k, grant, who: String(grant[k.target] ?? '') })),
          );
          return rows.length === 0 ? (
            <Empty>
              <p>No grants on this upstream's tools.</p>
            </Empty>
          ) : (
            <DataTable
              label={`Grants on ${u.id}`}
              rows={rows}
              rowKey={(r) => `${r.kind}:${r.who}:${r.grant.tool_name}`}
              columns={[
                { label: 'Tool', head: true, wrap: true, cell: (r) => <code>{r.grant.tool_name}</code> },
                { label: 'Kind', cell: (r) => r.label },
                { label: 'Holder', wrap: true, cell: (r) => <code>{r.who}</code> },
                {
                  label: 'Actions',
                  actions: true,
                  hiddenLabel: true,
                  cell: (r) => (
                    <button
                      type="button"
                      class="button button-small button-quiet"
                      aria-disabled={change.status === 'pending' || undefined}
                      onClick={() =>
                        change.status !== 'pending' &&
                        void runChange('DELETE', { kind: r.kind, target_id: r.who, tool_name: r.grant.tool_name })
                      }
                    >
                      Remove<span class="visually-hidden"> {`${r.label} ${r.who} on ${r.grant.tool_name}`}</span>
                    </button>
                  ),
                },
              ]}
            />
          );
        }}
      </Show>
    </Section>
  );
}
