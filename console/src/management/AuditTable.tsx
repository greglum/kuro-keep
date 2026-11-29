import { useRef, useState } from 'preact/hooks';
import { downloadCsv, nextCursor, requestAll } from '../lib/api.ts';
import { manyIssuers, personLabel, short } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import type { AuditEvent, Principal } from '../lib/types.ts';
import { Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';
import {
  AUDIT_TARGET_KINDS,
  buildAuditExportBody,
  buildAuditQuery,
  EMPTY_AUDIT_FILTERS,
  EXPORT_WINDOWS,
  hasAuditFilters,
  type AuditFilters,
  type AuditTarget,
  type AuditTargetKind,
  type ExportDays,
} from './recordFilters.ts';
import { EXPORT_LIMIT, LIMIT, exportNotice, parseDays, usePaged } from './Records.tsx';

function outcomeBadge(outcome: AuditEvent['outcome']) {
  return outcome === 'success' ? <span class="badge badge-ok">Succeeded</span> : <span class="badge badge-off">Refused</span>;
}

export function AuditHistoryLink({ kind, id, label = id }: { kind: AuditTargetKind; id: string; label?: string }) {
  return (
    <a class="button button-small button-quiet" href={href('operations', 'audit', kind, id)}>
      Audit history<span class="visually-hidden"> for {label}</span>
    </a>
  );
}

export function AuditTable({ target }: { target: AuditTarget }) {
  const [filters, setFilters] = useState<AuditFilters>({ ...EMPTY_AUDIT_FILTERS, ...target });
  const [draft, setDraft] = useState({ action: '', targetId: target.targetId });
  const [exportDays, setExportDays] = useState<ExportDays>(30);
  const outcomeSelectRef = useRef<HTMLSelectElement | null>(null);
  const actionInputRef = useRef<HTMLInputElement | null>(null);
  const targetInputRef = useRef<HTMLInputElement | null>(null);
  const { load, reload, pager, resetPaging } = usePaged<AuditEvent>(
    '/admin/audit',
    buildAuditQuery(filters, undefined, LIMIT),
  );
  const [people] = useLoad('audit-people', (signal) => requestAll<Principal>('/admin/principals', { signal }));
  const [notice, setNotice] = useState('');
  const [exportState, runExport] = useAction(async (body: Record<string, string | number>) => {
    const r = await downloadCsv('/admin/audit/export', body, 'kurokeep-audit.csv');
    setNotice(exportNotice(r));
    return { data: r, requestId: r.requestId };
  });

  const all = people.status === 'ok' ? people.data.items : [];
  const many = manyIssuers(all);
  const names = new Map(all.map((p) => [p.id, personLabel(p, many)]));
  const draftFilters = { action: draft.action.trim(), targetId: draft.targetId.trim() };
  const effectiveFilters = { ...filters, ...draftFilters };
  const filtered = hasAuditFilters(filters);
  const exportFiltered = hasAuditFilters(effectiveFilters);
  const targetPending = draftFilters.targetId !== filters.targetId;
  const filterPending = targetPending || draftFilters.action !== filters.action;

  const update = (patch: Partial<AuditFilters>) => {
    setFilters((prev) => ({ ...prev, ...patch }));
    resetPaging();
    setNotice('');
  };

  return (
    <>
      <form
        class="form"
        role="search"
        aria-label="Filter audit events"
        onSubmit={(e) => {
          e.preventDefault();
          update(draftFilters);
          (targetPending ? targetInputRef : actionInputRef).current?.focus();
        }}
      >
        <div class="form-grid">
          <label class="field">
            <span>Outcome</span>
            <select
              ref={outcomeSelectRef}
              value={filters.outcome}
              onChange={(e) => update({ outcome: e.currentTarget.value })}
            >
              <option value="">All outcomes</option>
              <option value="success">Succeeded</option>
              <option value="refused">Refused</option>
            </select>
          </label>
          <label class="field">
            <span>Target kind</span>
            <select
              value={filters.targetKind}
              onChange={(e) => {
                setDraft({ ...draft, targetId: '' });
                update({ targetKind: e.currentTarget.value, targetId: '' });
              }}
            >
              <option value="">All target kinds</option>
              {AUDIT_TARGET_KINDS.map((k) => (
                <option key={k} value={k}>
                  {k}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            <span>Target ID</span>
            <input
              ref={targetInputRef}
              type="text"
              name="target_id"
              autocomplete="off"
              spellcheck={false}
              disabled={!filters.targetKind}
              value={draft.targetId}
              onInput={(e) => setDraft({ ...draft, targetId: e.currentTarget.value })}
            />
          </label>
          <label class="field">
            <span>Who</span>
            <select value={filters.actor} onChange={(e) => update({ actor: e.currentTarget.value })}>
              <option value="">All actors</option>
              {all.map((p) => (
                <option key={p.id} value={p.id}>
                  {personLabel(p, many)}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            <span>Action</span>
            <input
              ref={actionInputRef}
              type="text"
              maxLength={128}
              placeholder="e.g. grant.create"
              value={draft.action}
              onInput={(e) => setDraft({ ...draft, action: e.currentTarget.value })}
            />
          </label>
          <label class="field">
            <span>Export window</span>
            <select value={String(exportDays)} onChange={(e) => setExportDays(parseDays(e.currentTarget.value))}>
              {EXPORT_WINDOWS.map((d) => (
                <option key={d} value={String(d)}>
                  Last {d} days
                </option>
              ))}
            </select>
          </label>
        </div>
        <div class="form-actions">
          {filterPending && (
            <button type="submit" class="button button-small">
              Apply filters
            </button>
          )}
          <button
            type="button"
            class="button button-small"
            aria-disabled={exportState.status === 'pending' || undefined}
            onClick={() => {
              if (exportState.status === 'pending') return;
              if (filterPending) update(draftFilters);
              setNotice('');
              void runExport(buildAuditExportBody(effectiveFilters, exportDays, EXPORT_LIMIT));
            }}
          >
            {exportState.status === 'pending'
              ? 'Exporting CSV'
              : exportFiltered
                ? `Export filtered CSV (${exportDays}d)`
                : `Export CSV (${exportDays}d)`}
          </button>
          {(filtered || filterPending) && (
            <button
              type="button"
              class="button button-small button-quiet"
              onClick={() => {
                setDraft({ action: '', targetId: '' });
                setFilters(EMPTY_AUDIT_FILTERS);
                resetPaging();
                setNotice('');
                outcomeSelectRef.current?.focus();
              }}
            >
              Clear filters
            </button>
          )}
        </div>
      </form>
      <Announce text={notice} />
      <ActionStatus state={exportState} pending="Preparing audit CSV" />
      <Show load={load} label="Loading audit events" retry={reload}>
        {(page) => (
          <>
            {page.items.length === 0 ? (
              <Empty>
                <p>
                  {filtered ? 'No retained audit events match the current filters.' : 'No audit events in the retention window.'}
                </p>
              </Empty>
            ) : (
              <DataTable
                label="Audit events table"
                rows={page.items}
                rowKey={(a) => String(a.id)}
                columns={[
                  {
                    label: 'Action',
                    head: true,
                    cell: (a) => <code>{a.action}</code>,
                  },
                  {
                    label: 'Target',
                    cell: (a) => (
                      <>
                        <span class="dim">{a.target_kind}</span> <code>{a.target_id}</code>
                      </>
                    ),
                  },
                  {
                    label: 'Who',
                    cell: (a) => (a.actor ? <span title={a.actor}>{names.get(a.actor) ?? short(a.actor)}</span> : 'System'),
                  },
                  { label: 'Outcome', cell: (a) => outcomeBadge(a.outcome) },
                  { label: 'When', cell: (a) => <Time value={a.at} /> },
                  { label: 'Request', cell: (a) => <code title={a.request_id ?? ''}>{short(a.request_id)}</code> },
                ]}
              />
            )}
            {pager(nextCursor(page))}
          </>
        )}
      </Show>
    </>
  );
}
