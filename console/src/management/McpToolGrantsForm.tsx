/**
 * Grants on one MCP upstream's tools: add one by picking an app, a person, or a group from the
 * loaded lists, see the existing ones, and remove them.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction, useLoadAll, type Load } from '../lib/hooks.ts';
import { manyIssuers, personLabel } from '../lib/format.ts';
import type { App, Group, Principal } from '../lib/types.ts';
import { SubmitButton } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';

type GrantKind = 'app' | 'user' | 'group';
interface Grant {
  tool_name: string;
  app_id?: string;
  principal_id?: string;
  group_id?: string;
}
export interface McpGrants {
  app_grants: Grant[];
  user_grants: Grant[];
  group_grants: Grant[];
}
interface Holder {
  id: string;
  label: string;
}

interface KindSpec {
  kind: GrantKind;
  label: string;
  many: string;
  placeholder: string;
  list: keyof McpGrants;
  target: keyof Grant;
}
const KIND: Record<GrantKind, KindSpec> = {
  app: { kind: 'app', label: 'App', many: 'apps', placeholder: 'App ID', list: 'app_grants', target: 'app_id' },
  user: {
    kind: 'user',
    label: 'Person',
    many: 'people',
    placeholder: 'Principal UUID',
    list: 'user_grants',
    target: 'principal_id',
  },
  group: {
    kind: 'group',
    label: 'Group',
    many: 'groups',
    placeholder: 'Group ID',
    list: 'group_grants',
    target: 'group_id',
  },
};
const KINDS = Object.values(KIND);

const named = (x: { id: string; display_name: string }): Holder => ({
  id: x.id,
  label: x.display_name === x.id ? x.id : `${x.display_name} (${x.id})`,
});

export function McpToolGrantsForm({
  upstreamId,
  base,
  toolNames,
  grants,
  reloadGrants,
}: {
  upstreamId: string;
  base: string;
  toolNames: string[];
  grants: Load<McpGrants>;
  reloadGrants: () => void;
}) {
  const [apps, reloadApps] = useLoadAll<App>('mcp-grant-apps', '/admin/apps');
  const [people, reloadPeople] = useLoadAll<Principal>('mcp-grant-people', '/admin/principals');
  const [groups, reloadGroups] = useLoadAll<Group>('mcp-grant-groups', '/admin/groups');
  const [change, runChange] = useAction(
    (method: 'POST' | 'DELETE', body: { kind: GrantKind; target_id: string; tool_name: string }) =>
      request<{ changed: number }>(`${base}/grants`, { method, body }),
    reloadGrants,
  );
  const [kind, setKind] = useState<GrantKind>('app');
  const [manualId, setManualId] = useState(false);

  const persons = people.status === 'ok' ? people.data.items : [];
  const withIssuer = manyIssuers(persons);
  const holders: Record<GrantKind, Holder[]> = {
    app: apps.status === 'ok' ? apps.data.items.map(named) : [],
    user: persons.map((p) => ({ id: p.id, label: personLabel(p, withIssuer) })),
    group: groups.status === 'ok' ? groups.data.items.map(named) : [],
  };
  const sources = {
    app: { load: apps, reload: reloadApps },
    user: { load: people, reload: reloadPeople },
    group: { load: groups, reload: reloadGroups },
  };
  const current = KIND[kind];
  const source = sources[kind];
  const useManual = manualId || source.load.status === 'error';

  return (
    <>
      <h3>Grants</h3>
      <p class="small">A call needs an app grant and a person or group grant on the same tool.</p>
      {toolNames.length > 0 && (
        <form
          class="form form-grid"
          onSubmit={(e) => {
            e.preventDefault();
            const f = new FormData(e.currentTarget);
            const target = String(f.get('target_id') ?? '').trim();
            if (target) void runChange('POST', { kind, target_id: target, tool_name: String(f.get('tool_name')) });
          }}
        >
          <label class="field">
            <span>Grant to</span>
            <select
              value={kind}
              onChange={(e) => {
                setKind(e.currentTarget.value as GrantKind);
                setManualId(false);
              }}
            >
              {KINDS.map((k) => (
                <option key={k.kind} value={k.kind}>
                  {k.label}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            <span>{current.label}</span>
            {useManual ? (
              <input
                key={`${kind}:manual`}
                name="target_id"
                type="text"
                required
                autocomplete="off"
                spellcheck={false}
                placeholder={current.placeholder}
              />
            ) : (
              <select key={kind} name="target_id" required disabled={holders[kind].length === 0}>
                <option value="">{`Choose from ${current.many}`}</option>
                {holders[kind].map((h) => (
                  <option key={h.id} value={h.id}>
                    {h.label}
                  </option>
                ))}
              </select>
            )}
          </label>
          <label class="field">
            <span>Tool</span>
            <select name="tool_name">
              {toolNames.map((name) => (
                <option key={name} value={name}>
                  {name}
                </option>
              ))}
            </select>
          </label>
          <div class="form-actions">
            <SubmitButton busy={change.status === 'pending'} disabled={!useManual && holders[kind].length === 0}>
              Add grant
            </SubmitButton>
          </div>
        </form>
      )}
      {toolNames.length > 0 && (
        <Show<{ items: unknown[]; truncated: boolean }> load={source.load} label={`Loading ${current.many}`} retry={source.reload}>
          {(list) => (
            <>
              {list.items.length === 0 ? (
                <p class="small">{`There are no ${current.many} to grant to yet.`}</p>
              ) : list.truncated ? (
                <p class="small">{`Only the first ${list.items.length} ${current.many} are listed.`}</p>
              ) : null}
              <p class="small">
                <button
                  type="button"
                  class="button button-small button-quiet"
                  onClick={() => setManualId((v) => !v)}
                >
                  {manualId ? `Choose from loaded ${current.many}` : 'Enter ID manually'}
                </button>
              </p>
            </>
          )}
        </Show>
      )}
      <ActionStatus state={change} pending="Saving grant" />
      <Show load={grants} label="Loading grants" retry={reloadGrants}>
        {(g) => {
          const rows = KINDS.flatMap((k) =>
            g[k.list].map((grant) => {
              const who = String(grant[k.target] ?? '');
              return { ...k, grant, who, name: holders[k.kind].find((h) => h.id === who)?.label };
            }),
          );
          return rows.length === 0 ? (
            <Empty>
              <p>No grants on this upstream's tools.</p>
            </Empty>
          ) : (
            <DataTable
              label={`Grants on ${upstreamId}`}
              rows={rows}
              rowKey={(r) => `${r.kind}:${r.who}:${r.grant.tool_name}`}
              columns={[
                { label: 'Tool', head: true, wrap: true, cell: (r) => <code>{r.grant.tool_name}</code> },
                { label: 'Kind', cell: (r) => r.label },
                { label: 'Holder', wrap: true, cell: (r) => r.name ?? <code>{r.who}</code> },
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
                      Remove<span class="visually-hidden"> {`${r.label} ${r.name ?? r.who} on ${r.grant.tool_name}`}</span>
                    </button>
                  ),
                },
              ]}
            />
          );
        }}
      </Show>
    </>
  );
}
