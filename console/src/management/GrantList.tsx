/**
 * Every grant in one list, as sentences: who can do what. Grants come from `/admin/grants` (four
 * types) and `/admin/corpus-grants`, every page of each; removal sends back the fields that identify
 * the row.
 */
import { useEffect, useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { manyIssuers, personLabel } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { Grant, GrantType } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { SubmitButton, Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { Dialog } from '../components/Dialog.tsx';
import type { Options } from './GrantForm.tsx';

interface CorpusRow {
  type: 'app' | 'user' | 'group' | 'document';
  resource: string;
  corpus: string;
  app?: string;
  principal?: string;
  group?: string;
  document?: string;
  granted_at?: string;
}

interface Row {
  key: string;
  who: string;
  whoTag?: 'app' | 'group';
  can: string;
  at: string | undefined;
  path: string;
  body: Record<string, unknown>;
}

const TYPES: GrantType[] = ['user_app', 'group_app', 'app_resource', 'user_resource', 'group_resource', 'publisher'];

export function GrantList({ options, version }: { options: Options; version: number }) {
  const [list, reload] = useLoad('grant-list', async (signal) => {
    const [grants, corpus] = await Promise.all([
      Promise.all(
        TYPES.map((type) =>
          requestAll<Grant>('/admin/grants', { signal, query: { type } }).then((r) => ({
            items: r.data.items.map((g) => ({ ...g, type })),
            truncated: r.data.truncated,
          })),
        ),
      ),
      requestAll<CorpusRow>('/admin/corpus-grants', { signal }).then((r) => r.data),
    ]);
    const data = {
      grants: grants.flatMap((g) => g.items),
      corpus: corpus.items,
      partial: grants.some((g) => g.truncated) || corpus.truncated,
    };
    return { data, requestId: '' };
  });
  useEffect(() => {
    if (version > 0) reload();
  }, [version, reload]);
  const [confirm, setConfirm] = useState<Row | null>(null);
  const [remove, runRemove, resetRemove] = useAction(
    (row: Row) => request<unknown>(row.path, { method: 'DELETE', body: row.body }),
    () => {
      setConfirm(null);
      reload();
    },
    reload,
  );

  const many = manyIssuers(options.principals);
  const person = (id: string | undefined) => {
    const p = options.principals.find((x) => x.id === id);
    return p ? personLabel(p, many) : (id ?? '');
  };
  const appName = (id: string | undefined) => options.apps.find((x) => x.id === id)?.display_name ?? id ?? '';
  const resName = (id: string | undefined) => options.resources.find((x) => x.id === id)?.display_name ?? id ?? '';

  const rows = (data: { grants: Grant[]; corpus: CorpusRow[] }): Row[] => [
    ...data.grants.map((g, i): Row => {
      const body: Record<string, unknown> = { type: g.type };
      for (const f of ['principal_id', 'group_id', 'app_id', 'resource_id', 'operation'] as const) if (g[f]) body[f] = g[f];
      const onRes = `${g.operation ?? ''} on ${resName(g.resource_id)}`;
      const can =
        g.type === 'user_app' || g.type === 'group_app'
          ? `open ${appName(g.app_id)}`
          : g.type === 'publisher'
            ? `publish ${appName(g.app_id)}`
            : `call ${onRes}`;
      const isApp = g.type === 'app_resource';
      const isGroup = g.type === 'group_app' || g.type === 'group_resource';
      return {
        key: `g${i}`,
        who: isApp ? appName(g.app_id) : isGroup ? (g.group_id ?? '') : person(g.principal_id),
        ...(isApp ? { whoTag: 'app' as const } : isGroup ? { whoTag: 'group' as const } : {}),
        can,
        at: g.granted_at,
        path: '/admin/grants',
        body,
      };
    }),
    ...data.corpus.map((c, i): Row => {
      const body: Record<string, unknown> = { type: c.type, resource: c.resource, corpus: c.corpus };
      if (c.app) body['app'] = c.app;
      if (c.principal) body['principal'] = c.principal;
      if (c.group) body['group'] = c.group;
      if (c.document) body['document'] = c.document;
      const can =
        c.type === 'document' ? `see document ${c.document} in ${c.corpus}` : `search ${c.corpus} in ${resName(c.resource)}`;
      return {
        key: `c${i}`,
        who: c.app ? appName(c.app) : c.group ? c.group : person(c.principal),
        ...(c.type === 'app' ? { whoTag: 'app' as const } : c.type === 'group' ? { whoTag: 'group' as const } : {}),
        can,
        at: c.granted_at,
        path: '/admin/corpus-grants',
        body,
      };
    }),
  ];

  return (
    <Section title="Current grants" panel={false}>
      <Show load={list} label="Loading grants" retry={reload}>
        {(data) => {
          const all = rows(data);
          return (
            <>
              {data.partial && (
                <p class="notice notice-warn">Not every grant is shown: the console reads at most 10,000 grants of each kind.</p>
              )}
              {remove.status === 'ok' && (
                <ActionStatus state={remove} success={() => <p>Removed. The next request that needs it is refused.</p>} />
              )}
              {all.length === 0 ? (
                <Empty>
                  <p>No grants yet. Use the form above to add the first one.</p>
                </Empty>
              ) : (
                <DataTable
                  label="Grants table"
                  rows={all}
                  rowKey={(r) => r.key}
                  columns={[
                    {
                      label: 'Who',
                      head: true,
                      cell: (r) => (
                        <>
                          {r.who}
                          {r.whoTag && <span class="dim"> ({r.whoTag})</span>}
                        </>
                      ),
                    },
                    { label: 'Can', wrap: true, cell: (r) => r.can },
                    { label: 'Since', cell: (r) => (r.at ? <Time value={r.at} /> : <span class="dim">Unknown</span>) },
                    {
                      label: 'Remove',
                      actions: true,
                      hiddenLabel: true,
                      cell: (r) => (
                        <button
                          type="button"
                          class="button button-small button-quiet"
                          onClick={() => {
                            resetRemove();
                            setConfirm(r);
                          }}
                        >
                          Remove
                          <span class="visually-hidden">
                            {' '}
                            grant: {r.who} can {r.can}
                          </span>
                        </button>
                      ),
                    },
                  ]}
                />
              )}
            </>
          );
        }}
      </Show>
      <Dialog open={confirm != null} title="Remove grant" onClose={() => setConfirm(null)}>
        {confirm && (
          <form
            class="form"
            onSubmit={(e) => {
              e.preventDefault();
              void runRemove(confirm);
            }}
          >
            <p>
              <strong>{confirm.who}</strong> will no longer {confirm.can}. The next request that needs it is refused; work already
              running keeps its recorded authorization.
            </p>
            <ActionStatus state={remove} pending="Removing" />
            <div class="form-actions">
              <SubmitButton busy={remove.status === 'pending'} class="button button-danger">
                Remove grant
              </SubmitButton>
              <button type="button" class="button" data-autofocus onClick={() => setConfirm(null)}>
                Cancel
              </button>
            </div>
          </form>
        )}
      </Dialog>
    </Section>
  );
}
