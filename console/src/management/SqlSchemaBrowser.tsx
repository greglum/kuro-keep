/**
 * Tables and views the resource login can see: `GET /admin/resources/{id}/schema` (docs/SQL.md).
 * Each load runs a bounded query on the database, so it starts only when the panel opens. SQL
 * Server lists the write permissions the login holds as warnings, shown before the tables. With
 * `onInsert`, a column name is a button that types it into the statement last edited.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useLoad } from '../lib/hooks.ts';
import { Empty, Show } from '../components/State.tsx';
import { DataTable } from '../components/Table.tsx';

interface SchemaColumn {
  name: string;
  type: string;
  nullable: boolean;
}

interface SchemaTable {
  name: string;
  kind: string;
  columns: SchemaColumn[];
}

interface SchemaAnswer {
  engine: string;
  schema: string;
  tables: SchemaTable[];
  truncated: boolean;
  warnings: string[];
}

export interface InsertTarget {
  /** The operation whose statement receives the name, for the button's accessible name. */
  label: string;
  insert: (text: string) => void;
}

export function SqlSchemaBrowser({
  resourceId,
  revision,
  target,
}: {
  resourceId: string;
  revision: number;
  /** Where a picked column name goes; absent until a statement has been edited. */
  target?: InsertTarget | null;
}) {
  const [opened, setOpened] = useState(false);
  return (
    <details class="corpora" onToggle={(e) => e.currentTarget.open && setOpened(true)}>
      <summary>Schema (revision {revision})</summary>
      {opened && <SchemaLoaded key={`${resourceId}-${revision}`} resourceId={resourceId} target={target ?? null} />}
    </details>
  );
}

const matches = (t: SchemaTable, q: string) =>
  t.name.toLowerCase().includes(q) || t.columns.some((c) => c.name.toLowerCase().includes(q));

function SchemaLoaded({ resourceId, target }: { resourceId: string; target: InsertTarget | null }) {
  const [load, reload] = useLoad(`schema-${resourceId}`, (signal) =>
    request<SchemaAnswer>(`/admin/resources/${encodeURIComponent(resourceId)}/schema`, { signal }),
  );
  const [query, setQuery] = useState('');
  const filterId = `schema-filter-${resourceId}`;
  return (
    <div class="sql-schema">
      <Show load={load} label="Reading the schema" retry={reload}>
        {(s) => {
          const q = query.trim().toLowerCase();
          const shown = q ? s.tables.filter((t) => matches(t, q)) : s.tables;
          return (
            <>
              {s.warnings.length > 0 && (
                <div class="notice notice-warn" role="alert">
                  <p class="notice-title">This login can change data</p>
                  <p>
                    SQL Server has no read-only transaction, so the login’s permissions are the main guard. Grant it SELECT on the
                    approved views and nothing else. It holds:
                  </p>
                  <ul>
                    {s.warnings.map((w) => (
                      <li key={w}>
                        <code>{w}</code>
                      </li>
                    ))}
                  </ul>
                </div>
              )}
              {s.truncated && (
                <p class="notice notice-warn">
                  Only part of the schema is listed: it passed a bound (200 tables, 200 columns per table, 5,000 columns or 1
                  MiB).
                </p>
              )}
              <div class="toolbar">
                <label class="field field-narrow" for={filterId}>
                  <span>Find a table or column</span>
                  <input
                    id={filterId}
                    type="search"
                    autocomplete="off"
                    spellcheck={false}
                    value={query}
                    onInput={(e) => setQuery(e.currentTarget.value)}
                    onKeyDown={(e) => e.key === 'Enter' && e.preventDefault()}
                  />
                </label>
                <p class="result-count" aria-live="polite">
                  {shown.length === s.tables.length
                    ? `${s.tables.length} in ${s.schema}`
                    : `${shown.length} of ${s.tables.length} shown`}
                </p>
              </div>
              {target === null && s.tables.length > 0 && (
                <p class="small">Click in a statement, then pick a column here to insert its name.</p>
              )}
              {s.tables.length === 0 ? (
                <Empty>
                  <p>
                    The login sees no tables or views in <code>{s.schema}</code>.
                  </p>
                </Empty>
              ) : shown.length === 0 ? (
                <Empty>
                  <p>Nothing matches.</p>
                </Empty>
              ) : (
                <ul class="sql-tables">
                  {shown.map((t) => (
                    <li key={t.name}>
                      <details open={q !== ''}>
                        <summary>
                          <code>{t.name}</code> <span class="badge">{t.kind}</span>{' '}
                          <span class="dim">
                            {t.columns.length} {t.columns.length === 1 ? 'column' : 'columns'}
                          </span>
                        </summary>
                        <DataTable
                          label={`Columns of ${t.name}`}
                          rows={t.columns}
                          rowKey={(c) => c.name}
                          columns={[
                            {
                              label: 'Column',
                              head: true,
                              cell: (c) =>
                                target ? (
                                  <button
                                    type="button"
                                    class="button button-small button-quiet"
                                    onClick={() => target.insert(c.name)}
                                  >
                                    <code>{c.name}</code>
                                    <span class="visually-hidden"> (insert into the statement of {target.label})</span>
                                  </button>
                                ) : (
                                  <code>{c.name}</code>
                                ),
                            },
                            { label: 'Type', cell: (c) => <code>{c.type}</code> },
                            { label: 'Null', cell: (c) => (c.nullable ? 'Nullable' : 'Not null') },
                          ]}
                        />
                      </details>
                    </li>
                  ))}
                </ul>
              )}
            </>
          );
        }}
      </Show>
    </div>
  );
}
