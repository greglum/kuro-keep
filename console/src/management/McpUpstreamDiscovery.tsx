/**
 * "Discover tools" on the MCP upstreams list: one explicit click asks for one discovery through
 * `POST /admin/mcp-upstreams/{id}/discover`, and nothing else on the page ever does. The answer lives
 * only in component state, so a reload or a visit later shows nothing until the next click. It is
 * shown only while the loaded list still holds that record unchanged. Tool names and descriptions
 * come from the upstream and are untrusted, so they render as plain text only.
 */
import { useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction, type ActionState } from '../lib/hooks.ts';
import { Section } from '../components/Page.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty } from '../components/State.tsx';
import type { McpToolDiscovery, McpUpstream } from './mcpUpstreamBody.ts';

const discoverPath = (id: string) => `/admin/mcp-upstreams/${encodeURIComponent(id)}/discover`;
const sameRecord = (a: McpUpstream, b: McpUpstream | null) => b?.id === a.id && b.updated_at === a.updated_at;
/** Whether the discovery's record is still in the loaded list as it was when asked. */
const current = (target: McpUpstream | null, rows: readonly McpUpstream[]) => rows.some((u) => sameRecord(u, target));

export interface ToolDiscovery {
  state: ActionState<McpToolDiscovery>;
  /** The record the current or last discovery was for. */
  target: McpUpstream | null;
  busy: boolean;
  start: (u: McpUpstream) => void;
}

/** One discovery at a time for the whole list. A click while one is pending sends nothing. */
export function useToolDiscovery(): ToolDiscovery {
  const [target, setTarget] = useState<McpUpstream | null>(null);
  // `busy` is from the last render, so two clicks in one task would both pass it and the second
  // would relabel the first one's answer. This ref closes that gap before the target changes.
  const startedRef = useRef(false);
  const [state, run] = useAction((u: McpUpstream) => request<McpToolDiscovery>(discoverPath(u.id), { method: 'POST' }));
  const busy = state.status === 'pending';
  return {
    state,
    target,
    busy,
    start: (u) => {
      if (startedRef.current) return;
      startedRef.current = true;
      setTarget(u);
      void run(u).finally(() => {
        startedRef.current = false;
      });
    },
  };
}

/** The row button. It stays focusable while busy (as SubmitButton does), but a click then does nothing. */
export function DiscoverButton({ u, discovery }: { u: McpUpstream; discovery: ToolDiscovery }) {
  return (
    <button
      type="button"
      class="button button-small button-quiet"
      aria-disabled={discovery.busy || undefined}
      onClick={() => discovery.start(u)}
    >
      {discovery.busy && sameRecord(u, discovery.target) ? 'Discovering' : 'Discover tools'}
      <span class="visually-hidden"> {u.id}</span>
    </button>
  );
}

const toolCount = (n: number) => `${n} ${n === 1 ? 'tool' : 'tools'}`;

/** Pending and error lines, in a live region that stays mounted above the list. */
export function DiscoveryStatus({ discovery, rows }: { discovery: ToolDiscovery; rows: readonly McpUpstream[] }) {
  const name = discovery.target?.id ?? '';
  const live = current(discovery.target, rows);
  return (
    <ActionStatus
      state={discovery.state}
      pending={`Asking ${name} for its tools`}
      announce={(d) => (live ? `${d.id} lists ${toolCount(d.tools.length)}.` : '')}
    />
  );
}

/**
 * The last answer, below the list. Hidden once `rows` no longer holds the record as it was when
 * asked, so an edit, a delete, or a reload that drops it (even mid-request) never shows old tools.
 */
export function DiscoveryResult({ discovery, rows }: { discovery: ToolDiscovery; rows: readonly McpUpstream[] }) {
  const { state, target } = discovery;
  if (state.status !== 'ok' || !target) return null;
  if (!current(target, rows)) return null;
  const d = state.data;
  return (
    <Section title={`Tools from ${target.display_name}`}>
      <p class="small">
        Listed now by the upstream and not saved. Names and descriptions are the upstream's own text, shown as written.
      </p>
      <dl class="facts facts-inline">
        <div>
          <dt>Upstream</dt>
          <dd>
            <code>{d.id}</code>
          </dd>
        </div>
        <div>
          <dt>Protocol version</dt>
          <dd>
            <code>{d.protocol_version}</code>
          </dd>
        </div>
        <div>
          <dt>Tools</dt>
          <dd>
            {d.tools.length} in {d.pages} {d.pages === 1 ? 'page' : 'pages'}
          </dd>
        </div>
      </dl>
      {d.tools.length === 0 ? (
        <Empty>
          <p>The upstream lists no tools.</p>
        </Empty>
      ) : (
        <DataTable
          label={`Tools from ${d.id}`}
          rows={d.tools.map((tool, i) => ({ tool, i }))}
          rowKey={(r) => String(r.i)}
          columns={[
            { label: 'Name', head: true, wrap: true, cell: (r) => <code>{r.tool.name}</code> },
            {
              label: 'Description',
              wrap: true,
              cell: (r) => r.tool.description || <span class="dim">None</span>,
            },
          ]}
        />
      )}
    </Section>
  );
}
