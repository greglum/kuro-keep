import { useRef, useState } from 'preact/hooks';
import { downloadCsv, nextCursor, requestAll } from '../lib/api.ts';
import { billing, manyIssuers, personLabel, short } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import type { AuditEvent, Principal } from '../lib/types.ts';
import { Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';
import { exactDollars } from './accountingBody.ts';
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

const DETAIL_LABELS = new Map([
  ['to', 'Result'],
  ['reason', 'Reason'],
  ['code', 'Refusal code'],
  ['input_tokens', 'Input tokens'],
  ['output_tokens', 'Output tokens'],
  ['cost_micros', 'Cost'],
  ['token_limit', 'Token limit'],
  ['cost_limit_micros', 'Cost limit'],
  ['monthly_budget_micros', 'Monthly budget'],
  ['rpm_limit', 'Requests per minute limit'],
  ['tpm_limit', 'Tokens per minute limit'],
]);
/** Keys where the server's null means the allowance is uncapped. */
const ALLOWANCES = new Set(['cost_limit_micros', 'monthly_budget_micros', 'rpm_limit', 'tpm_limit']);
const INEXACT = 'Cannot be shown exactly';

/** Parsing has already rounded a number past the safe range, so its digits are never shown. */
function detailJson(value: unknown): string {
  return JSON.stringify(value, (_, v: unknown) =>
    typeof v === 'number' && Math.abs(v) > Number.MAX_SAFE_INTEGER ? INEXACT : v,
  );
}

function detailValue(key: string, value: unknown): string {
  if (value === null) {
    if (ALLOWANCES.has(key)) return 'No limit';
    return key.endsWith('_micros') || key.endsWith('_tokens') ? 'Not recorded' : 'null';
  }
  if (typeof value === 'number') {
    if (key.endsWith('_micros')) return Number.isSafeInteger(value) ? exactDollars(value) : INEXACT;
    return Math.abs(value) > Number.MAX_SAFE_INTEGER ? INEXACT : String(value);
  }
  if (key === 'to' && typeof value === 'string') return billing(value);
  return typeof value === 'string' && value !== '' ? value : detailJson(value);
}

function AuditDetail({ event }: { event: AuditEvent }) {
  const { detail } = event;
  const record = typeof detail === 'object' && detail !== null && !Array.isArray(detail);
  const entries: [string, unknown][] = record
    ? Object.entries(detail)
    : detail == null || detail === '' || (Array.isArray(detail) && detail.length === 0)
      ? []
      : [['value', detail]];
  if (entries.length === 0) return <span class="dim">None</span>;
  return (
    <details>
      <summary>
        Details
        <span class="visually-hidden">
          {' '}
          for {event.action} event {event.id}
        </span>
      </summary>
      <dl class="facts">
        {entries.map(([key, value]) => (
          <div key={key}>
            <dt>{DETAIL_LABELS.get(key) ?? key}</dt>
            <dd>{detailValue(key, value)}</dd>
          </div>
        ))}
      </dl>
    </details>
  );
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
                  { label: 'Details', wrap: true, cell: (a) => <AuditDetail event={a} /> },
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
