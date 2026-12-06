/**
 * The tools of one MCP upstream, opened from its row: turn the upstream on or off, sync its tools
 * (`POST .../sync` pins each definition by SHA-256), approve or revoke each pinned tool, and
 * grant a tool to an app, a person, or a group (`McpToolGrantsForm`). Tools can be approved one
 * at a time or, when their schema can be checked, several at once. `/mcp` serves a tool only when the upstream is on,
 * the tool is approved for the hash it has now, and the app and the person (or one of their
 * groups) both hold a grant on it. Approving sends the hash and registration revision shown; each row shows the whole definition
 * that hash covers (`McpToolDefinition`). Tool text comes from the upstream and renders as plain
 * text only.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { Section } from '../components/Page.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import type { McpUpstream } from './mcpUpstreamBody.ts';
import { McpToolDefinition } from './McpToolDefinition.tsx';
import { McpToolGrantsForm, type McpGrants } from './McpToolGrantsForm.tsx';
import {
  bulkApproveBody,
  isBulkEligible,
  pruneSelection,
  reviewOf,
  selectAll,
  selectedTools,
  type Selection,
} from './mcpToolSelection.ts';

/** One row of `GET .../tools`. */
export interface McpPinnedTool {
  tool_name: string;
  title: string | null;
  description: string;
  input_schema_json: string | null;
  annotations_json: string | null;
  /** The server left stored annotations out because they expand past 16 KiB. */
  annotations_omitted?: boolean;
  definition_sha256: string;
  upstream_updated_at: string;
  approved: boolean;
  approved_sha256: string | null;
  drifted: boolean;
  removed_upstream: boolean;
  schema_supported?: boolean;
  schema_error?: string | null;
}

interface SyncAnswer {
  sync: { added: number; changed: number; removed: number; unapproved: number };
}

const short = (hash: string) => hash.slice(0, 12);

function SchemaProblem({ t }: { t: McpPinnedTool }) {
  if (t.schema_supported !== false) return null;
  return (
    <>
      {' '}
      <span class="badge badge-bad" title={t.schema_error ?? undefined}>
        Schema unsupported
      </span>
      <p class="small">{t.schema_error}</p>
    </>
  );
}

function ToolState({ t }: { t: McpPinnedTool }) {
  if (t.removed_upstream) return <span class="badge badge-off">Removed upstream</span>;
  if (t.drifted) return <span class="badge badge-bad">Changed since approval</span>;
  return t.approved ? <span class="badge badge-ok">Approved</span> : <span class="badge">Not approved</span>;
}

export function McpUpstreamTools({ u, onChanged }: { u: McpUpstream; onChanged: () => void }) {
  const base = `/admin/mcp-upstreams/${encodeURIComponent(u.id)}`;
  const [tools, reloadTools] = useLoad(`mcp-tools:${u.id}:${u.updated_at}`, (signal) => requestAll<McpPinnedTool>(`${base}/tools`, { signal }));
  const [grants, reloadGrants] = useLoad(`mcp-grants:${u.id}`, (signal) => request<McpGrants>(`${base}/grants`, { signal }));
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
  const syncRef = useRef<HTMLButtonElement>(null);
  const bulkBarRef = useRef<HTMLDivElement>(null);
  const bulkBarHadFocusRef = useRef(false);
  const [selection, setSelection] = useState<Selection>(new Map());
  const [bulk, runBulk] = useAction(
    (chosen: McpPinnedTool[]) =>
      request<{ approved: number }>(`${base}/approve-tools`, { method: 'POST', body: bulkApproveBody(chosen, u.updated_at) }),
    () => {
      setSelection(new Map());
      reloadTools();
    },
  );
  const pinned = tools.status === 'ok' ? tools.data.items : [];
  const eligible = pinned.filter((t) => isBulkEligible(t, u.updated_at));
  const chosen = selectedTools(pinned, selection, u.updated_at);
  const saving = approval.status === 'pending' || bulk.status === 'pending';
  const allChosen = eligible.length > 0 && chosen.length === eligible.length;

  useEffect(() => {
    setSelection(new Map());
  }, [u.id]);

  useEffect(() => {
    if (tools.status === 'ok') {
      setSelection((prev) => pruneSelection(tools.data.items, prev, u.updated_at));
    }
  }, [tools, u.updated_at]);

  useEffect(() => {
    const onFocusIn = (e: FocusEvent) => {
      bulkBarHadFocusRef.current = bulkBarRef.current?.contains(e.target as Node | null) ?? false;
    };
    const onPointerDown = (e: PointerEvent) => {
      // Safari and Firefox on macOS do not focus a button on click, so no `focusin` fires there.
      bulkBarHadFocusRef.current = bulkBarRef.current?.contains(e.target as Node | null) ?? false;
    };
    document.addEventListener('focusin', onFocusIn);
    document.addEventListener('pointerdown', onPointerDown);
    return () => {
      document.removeEventListener('focusin', onFocusIn);
      document.removeEventListener('pointerdown', onPointerDown);
    };
  }, []);

  useEffect(() => {
    if (eligible.length === 0 && bulkBarHadFocusRef.current) {
      bulkBarHadFocusRef.current = false;
      if (document.activeElement === null || document.activeElement === document.body) {
        syncRef.current?.focus();
      }
    }
  }, [eligible.length]);
  const tick = (t: McpPinnedTool, on: boolean) => {
    const next = new Map(selection);
    if (on) next.set(t.tool_name, reviewOf(t));
    else next.delete(t.tool_name);
    setSelection(next);
  };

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
          ref={syncRef}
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
      <ActionStatus
        state={bulk}
        pending="Approving tools"
        success={({ approved }) => (
          <p>
            Approved {approved} {approved === 1 ? 'tool' : 'tools'}.
          </p>
        )}
      />
      {pinned.some((t) => t.upstream_updated_at !== u.updated_at) && (
        <button type="button" class="button button-small" onClick={onChanged}>
          Refresh upstream for approval
        </button>
      )}
      {eligible.length > 0 && (
        <div ref={bulkBarRef} class="actions">
          <button
            type="button"
            class="button button-small"
            onClick={() => setSelection(allChosen ? new Map() : selectAll(eligible, u.updated_at))}
          >
            {allChosen ? 'Clear selection' : 'Select all valid'}
          </button>{' '}
          <button
            type="button"
            class="button button-small button-primary"
            aria-disabled={saving || chosen.length === 0 || undefined}
            onClick={() => !saving && chosen.length > 0 && void runBulk(chosen)}
          >
            Approve selected ({chosen.length})
          </button>
        </div>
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
                {
                  label: 'Select',
                  cell: (t) =>
                    isBulkEligible(t, u.updated_at) && (
                      <label class="check">
                        <input
                          type="checkbox"
                          checked={selection.get(t.tool_name) === reviewOf(t)}
                          onChange={(e) => tick(t, e.currentTarget.checked)}
                        />
                        <span class="visually-hidden">Select {t.tool_name}</span>
                      </label>
                    ),
                },
                { label: 'Tool', head: true, wrap: true, cell: (t) => <code>{t.tool_name}</code> },
                { label: 'Description', wrap: true, cell: (t) => t.description || <span class="dim">None</span> },
                { label: 'Definition', wrap: true, cell: (t) => <McpToolDefinition t={t} /> },
                {
                  label: 'State',
                  wrap: true,
                  cell: (t) => (
                    <>
                      <ToolState t={t} />
                      <SchemaProblem t={t} />
                    </>
                  ),
                },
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
                      saving || (next && (t.upstream_updated_at !== u.updated_at || t.schema_supported === false));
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
      <McpToolGrantsForm
        upstreamId={u.id}
        base={base}
        toolNames={pinned.map((t) => t.tool_name)}
        grants={grants}
        reloadGrants={reloadGrants}
      />
    </Section>
  );
}
