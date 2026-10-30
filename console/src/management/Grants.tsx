/**
 * One grant table: list, add, remove. Grants go through `/admin/grants` with a `type`, and corpus
 * grants through `/admin/corpus-grants`. Removal sends the same fields that identify the row.
 */
import { useState } from 'preact/hooks';
import { request, type Page as ListPage } from '../lib/api.ts';
import { when } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { OPERATIONS, type App, type Principal, type Resource } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { Dialog } from '../components/Dialog.tsx';

export interface Options {
  principals: Principal[];
  apps: App[];
  resources: Resource[];
}

type FieldName = 'principal_id' | 'app_id' | 'resource_id' | 'operation' | 'corpus_id';

const FIELDS: Record<string, FieldName[]> = {
  user_app: ['principal_id', 'app_id'],
  app_resource: ['app_id', 'resource_id', 'operation'],
  user_resource: ['principal_id', 'resource_id', 'operation'],
  publisher: ['principal_id', 'app_id'],
  corpus: ['principal_id', 'resource_id', 'corpus_id'],
};

const LABELS: Record<FieldName, string> = {
  principal_id: 'Person',
  app_id: 'App',
  resource_id: 'Resource',
  operation: 'Operation',
  corpus_id: 'Corpus ID',
};

const HELP: Record<string, string> = {
  user_app: 'Lets a person sign in to an app and load its protected files.',
  app_resource: 'Lets an app call an operation on a resource. Declared dependencies grant nothing.',
  user_resource: 'Lets a person run an operation on a resource through an app that is also granted.',
  publisher: 'Lets a person upload, activate and retire releases for one app. Publishers cannot change grants.',
  corpus: 'Lets a person’s searches reach one corpus. Matches from other corpora never leave the server.',
};

type Row = Partial<Record<FieldName, string>> & { granted_at?: string };

export function GrantsSection({ type, title, options }: { type: string; title: string; options: Options }) {
  const fields = FIELDS[type] ?? [];
  const isCorpus = type === 'corpus';
  const listPath = isCorpus ? '/admin/corpus-grants' : '/admin/grants';
  const [list, reload] = useLoad(`grants-${type}`, (signal) =>
    request<ListPage<Row>>(listPath, { signal, query: isCorpus ? { limit: 200 } : { type, limit: 200 } }),
  );
  const [add, runAdd] = useAction(
    (body: Row) => request<unknown>(listPath, { method: 'POST', body: isCorpus ? body : { type, ...body } }),
    reload,
  );
  const [confirm, setConfirm] = useState<Row | null>(null);
  const [remove, runRemove] = useAction(
    (body: Row) => request<unknown>(listPath, { method: 'DELETE', body: isCorpus ? body : { type, ...body } }),
    () => {
      setConfirm(null);
      reload();
    },
  );

  const name = (f: FieldName, v: string | undefined) => {
    if (!v) return '';
    if (f === 'principal_id') {
      const p = options.principals.find((x) => x.id === v);
      return p ? p.display_name || p.subject : v;
    }
    if (f === 'app_id') return options.apps.find((x) => x.id === v)?.display_name ?? v;
    if (f === 'resource_id') return options.resources.find((x) => x.id === v)?.display_name ?? v;
    return v;
  };

  return (
    <>
      <Section title={title}>
        <p class="small">{HELP[type]}</p>
        {remove.status === 'ok' && (
          <ActionStatus state={remove} success={() => <p>Removed. The next request that needs it is refused.</p>} />
        )}
        <Dialog open={confirm != null} title="Remove grant" onClose={() => setConfirm(null)}>
          {confirm && (
            <form
              class="form"
              onSubmit={(e) => {
                e.preventDefault();
                const body: Row = {};
                for (const f of fields) if (confirm[f]) body[f] = confirm[f];
                void runRemove(body);
              }}
            >
              <p>
                Remove this {title.toLowerCase()} grant for {fields.map((f) => name(f, confirm[f])).join(', ')}? The next request
                that needs it is refused. Work already running keeps its recorded authorization.
              </p>
              <ActionStatus state={remove} pending="Removing" />
              <div class="form-actions">
                <button type="button" class="button" onClick={() => setConfirm(null)}>
                  Cancel
                </button>
                <button type="submit" class="button button-danger" disabled={remove.status === 'pending'}>
                  Remove grant
                </button>
              </div>
            </form>
          )}
        </Dialog>
        <Show load={list} label="Loading grants">
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No grants of this kind.</p>
              </Empty>
            ) : (
              <div class="table-wrap" role="region" aria-label={`${title} table`} tabIndex={0}>
                <table>
                  <thead>
                    <tr>
                      {fields.map((f) => (
                        <th scope="col" key={f}>
                          {LABELS[f]}
                        </th>
                      ))}
                      <th scope="col">Granted</th>
                      <th scope="col">
                        <span class="visually-hidden">Actions</span>
                      </th>
                    </tr>
                  </thead>
                  <tbody>
                    {page.items.map((row, i) => (
                      <tr key={i}>
                        {fields.map((f) => (
                          <td key={f}>{f === 'operation' || f === 'corpus_id' ? <code>{row[f]}</code> : name(f, row[f])}</td>
                        ))}
                        <td>{when(row.granted_at)}</td>
                        <td>
                          <button
                            type="button"
                            class="button button-small button-danger"
                            disabled={remove.status === 'pending'}
                            onClick={() => setConfirm(row)}
                          >
                            Remove
                            <span class="visually-hidden"> grant for {fields.map((f) => name(f, row[f])).join(', ')}</span>
                          </button>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )
          }
        </Show>
      </Section>
      <Section title="Add a grant" id={`add-${type}`}>
        <form
          class="form form-inline"
          onSubmit={(e) => {
            e.preventDefault();
            const f = new FormData(e.currentTarget);
            const body: Row = {};
            for (const field of fields) body[field] = String(f.get(field) ?? '');
            void runAdd(body);
          }}
        >
          {fields.map((f) => (
            <label class="field" key={f}>
              <span>{LABELS[f]}</span>
              <FieldInput field={f} type={type} options={options} />
            </label>
          ))}
          <div class="form-actions">
            <button type="submit" class="button button-primary" disabled={add.status === 'pending'}>
              Grant
            </button>
          </div>
        </form>
        <ActionStatus state={add} pending="Granting" success={() => <p>Granted.</p>} />
      </Section>
    </>
  );
}

function FieldInput({ field, type, options }: { field: FieldName; type: string; options: Options }) {
  if (field === 'principal_id')
    return (
      <select name={field} required>
        {options.principals.map((p) => (
          <option key={p.id} value={p.id}>
            {p.display_name || p.subject}
          </option>
        ))}
      </select>
    );
  if (field === 'app_id')
    return (
      <select name={field} required>
        {options.apps.map((a) => (
          <option key={a.id} value={a.id}>
            {a.display_name} ({a.id})
          </option>
        ))}
      </select>
    );
  if (field === 'resource_id') {
    const resources = type === 'corpus' ? options.resources.filter((r) => r.kind === 'vector') : options.resources;
    return (
      <select name={field} required>
        {resources.map((r) => (
          <option key={r.id} value={r.id}>
            {r.display_name} ({r.kind})
          </option>
        ))}
      </select>
    );
  }
  if (field === 'operation')
    return (
      <select name={field} required>
        {OPERATIONS.map((op) => (
          <option key={op} value={op}>
            {op}
          </option>
        ))}
      </select>
    );
  return <input name={field} required autocomplete="off" spellcheck={false} />;
}
