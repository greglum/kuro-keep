/**
 * Every grant in one list, as sentences: who can do what. Grants come from `/admin/grants` (four
 * types, every page) and `/admin/corpus-grants` (one list of at most 1,000 rows); removal sends back
 * the fields that identify the row.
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
  type: 'app' | 'user' | 'document';
  resource: string;
  corpus: string;
  app?: string;
  principal?: string;
  document?: string;
  granted_at?: string;
}

type Kind = GrantType | 'corpus';

interface Row {
  key: string;
  kind: Kind;
  who: string;
  whoIsApp: boolean;
  can: string;
  at: string | undefined;
  path: string;
  body: Record<string, unknown>;
}

const KINDS: { id: Kind | 'all'; label: string }[] = [
  { id: 'all', label: 'All' },
  { id: 'user_app', label: 'App access' },
  { id: 'app_resource', label: 'App resources' },
  { id: 'user_resource', label: 'Person resources' },
  { id: 'corpus', label: 'Corpora' },
  { id: 'publisher', label: 'Publishers' },
];

const TYPES: GrantType[] = ['user_app', 'app_resource', 'user_resource', 'publisher'];

/** `/admin/corpus-grants` is not paged; it answers at most this many rows. */
const CORPUS_LIMIT = 1000;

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
      request<{ items: CorpusRow[] }>('/admin/corpus-grants', { signal }).then((r) => r.data.items),
    ]);
    const data = {
      grants: grants.flatMap((g) => g.items),
      corpus,
      partial: grants.some((g) => g.truncated) || corpus.length >= CORPUS_LIMIT,
    };
    return { data, requestId: '' };
  });
  useEffect(() => {
    if (version > 0) reload();
  }, [version, reload]);
  const [filter, setFilter] = useState<Kind | 'all'>('all');
  const [query, setQuery] = useState('');
  const [confirm, setConfirm] = useState<Row | null>(null);
  const [remove, runRemove, resetRemove] = useAction(
    (row: Row) => request<unknown>(row.path, { method: 'DELETE', body: row.body }),
    () => {
      setConfirm(null);
      reload();
    },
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
      for (const f of ['principal_id', 'app_id', 'resource_id', 'operation'] as const) if (g[f]) body[f] = g[f];
      const onRes = `${g.operation ?? ''} on ${resName(g.resource_id)}`;
      const can =
        g.type === 'user_app'
          ? `open ${appName(g.app_id)}`
          : g.type === 'publisher'
            ? `publish ${appName(g.app_id)}`
            : `call ${onRes}`;
      const isApp = g.type === 'app_resource';
      return {
        key: `g${i}`,
        kind: g.type,
        who: isApp ? appName(g.app_id) : person(g.principal_id),
        whoIsApp: isApp,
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
      if (c.document) body['document'] = c.document;
      const can =
        c.type === 'document' ? `see document ${c.document} in ${c.corpus}` : `search ${c.corpus} in ${resName(c.resource)}`;
      return {
        key: `c${i}`,
        kind: 'corpus',
        who: c.app ? appName(c.app) : person(c.principal),
        whoIsApp: c.type === 'app',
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
          const q = query.trim().toLowerCase();
          const shown = all.filter(
            (r) => (filter === 'all' || r.kind === filter) && (!q || `${r.who} ${r.can}`.toLowerCase().includes(q)),
          );
          return (
            <>
              <div class="toolbar">
                <div class="chips" role="group" aria-label="Show grants of one kind">
                  {KINDS.map((k) => {
                    const n = k.id === 'all' ? all.length : all.filter((r) => r.kind === k.id).length;
                    return (
                      <button
                        key={k.id}
                        type="button"
                        class="chip"
                        aria-pressed={filter === k.id}
                        onClick={() => setFilter(k.id)}
                      >
                        {k.label} <span class="chip-count">{n}</span>
                      </button>
                    );
                  })}
                </div>
                <label class="search">
                  <span class="visually-hidden">Find a grant</span>
                  <input
                    type="search"
                    placeholder="Find a person, app or resource"
                    value={query}
                    onInput={(e) => setQuery(e.currentTarget.value)}
                  />
                </label>
              </div>
              {data.partial && (
                <p class="notice notice-warn">
                  Not every grant is shown: the server lists at most {CORPUS_LIMIT.toLocaleString()} corpus grants, and the
                  console reads at most 10,000 grants of each kind.
                </p>
              )}
              {remove.status === 'ok' && (
                <ActionStatus state={remove} success={() => <p>Removed. The next request that needs it is refused.</p>} />
              )}
              {shown.length === 0 ? (
                <Empty>
                  <p>{all.length === 0 ? 'No grants yet. Use the form above to add the first one.' : 'No grants match.'}</p>
                </Empty>
              ) : (
                <DataTable
                  label="Grants table"
                  rows={shown}
                  rowKey={(r) => r.key}
                  columns={[
                    {
                      label: 'Who',
                      head: true,
                      cell: (r) => (
                        <>
                          {r.who}
                          {r.whoIsApp && <span class="dim"> (app)</span>}
                        </>
                      ),
                    },
                    { label: 'Can', cell: (r) => r.can },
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
