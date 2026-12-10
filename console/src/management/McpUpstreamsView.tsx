/**
 * Upstream MCP records at `#/resources/mcp-upstreams`: list by ID, register, edit, delete, and
 * discover tools. "Tools" on a row opens McpUpstreamTools.tsx, which turns the upstream on or off,
 * syncs and approves its tools, and grants them. The console contacts an upstream only when an
 * operator clicks "Discover tools" (McpUpstreamDiscovery.tsx) or "Sync tools". The console shows
 * whether a bearer reference is set, never the reference or the token.
 */
import type { ComponentChildren } from 'preact';
import { useEffect, useId, useRef, useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { Page, Section } from '../components/Page.tsx';
import { SubmitButton, Time } from '../components/Controls.tsx';
import { Dialog } from '../components/Dialog.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Announce, Empty, FieldError, fieldProps, Show, useFieldFeedback } from '../components/State.tsx';
import {
  createUpstreamBody,
  patchUpstreamBody,
  SECRET_FIELD,
  type McpUpstream,
  type Problem,
  type UpstreamAuthKind,
  type UpstreamDraft,
} from './mcpUpstreamBody.ts';
import { DiscoverButton, DiscoveryResult, DiscoveryStatus, useToolDiscovery } from './McpUpstreamDiscovery.tsx';
import { McpUpstreamTools } from './McpUpstreamTools.tsx';

const PATH = '/admin/mcp-upstreams';
const LIST_ID = 's-mcp-upstreams';
const EDIT_ID = 's-mcp-upstream-edit';
const editButtonId = (id: string) => `mcp-upstream-edit-${id}`;
const onePath = (id: string) => `${PATH}/${encodeURIComponent(id)}`;
const focusId = (id: string) => document.getElementById(id)?.focus();

function AuthCell({ u }: { u: McpUpstream }) {
  if (u.auth.kind === 'none') return <span class="dim">None</span>;
  const set = u.auth.secret?.set ?? false;
  return (
    <>
      Bearer <span class={`badge ${set ? 'badge-ok' : 'badge-bad'}`}>{set ? 'Set' : 'Unset'}</span>
    </>
  );
}

interface Editing {
  n: number;
  u: McpUpstream;
}

export function McpUpstreamsView({ nav }: { nav: ComponentChildren }) {
  const [list, reload] = useLoad('mcp-upstreams', (signal) => requestAll<McpUpstream>(PATH, { signal }));
  const [notice, setNotice] = useState('');
  // Each opening of the editor has its own number, so a save that finishes after its editor was
  // closed cannot touch the one opened since, even on the same record. The ref is the editor open
  // right now, set with the state rather than after the next render.
  const [editing, setEditing] = useState<Editing | null>(null);
  const editingRef = useRef<Editing | null>(null);
  const openedRef = useRef(0);
  const showEditor = (next: Editing | null) => {
    editingRef.current = next;
    setEditing(next);
  };
  const [deleting, setDeleting] = useState<McpUpstream | null>(null);
  // Each create remounts the form empty, so a second submit cannot resend the same ID.
  const [created, setCreated] = useState({ n: 0, text: '' });
  // The dialog returns focus to its opener as it closes, so the result is announced after that.
  const afterCloseRef = useRef('');
  const discovery = useToolDiscovery();
  const rows = list.status === 'ok' ? list.data.items : [];
  const [toolsId, setToolsId] = useState<string | null>(null);
  const toolsOf = rows.find((u) => u.id === toolsId);

  const [remove, runRemove, resetRemove] = useAction(
    (u: McpUpstream) => request<{ deleted: boolean; id: string }>(onePath(u.id), { method: 'DELETE' }),
    ({ id }) => {
      const text = `Deleted ${id}.`;
      if (editingRef.current?.u.id === id) showEditor(null);
      if (deleting?.id === id) {
        afterCloseRef.current = text;
        setDeleting(null);
      } else {
        setNotice(text);
      }
      reload();
    },
    ({ id }) => {
      if (editingRef.current?.u.id === id) showEditor(null);
      setNotice(`Deleted ${id}.`);
      reload();
    },
  );

  useEffect(() => {
    if (editing) focusId(EDIT_ID);
  }, [editing]);

  const cancelEdit = (id: string) => {
    showEditor(null);
    focusId(document.getElementById(editButtonId(id)) ? editButtonId(id) : LIST_ID);
  };

  return (
    <Page
      title="MCP upstreams"
      intro={
        <p>
          External MCP servers. Kurokeep contacts one only when an operator discovers or syncs its tools, or when a key with
          the <code>mcp.call</code> scope calls a tool on <code>/mcp</code> that is on, approved, and granted.
        </p>
      }
    >
      {nav}
      <Section title="Registered" id={LIST_ID} panel={false}>
        <Announce text={notice} />
        {!deleting && <ActionStatus state={remove} pending="Deleting" />}
        <DiscoveryStatus discovery={discovery} rows={rows} />
        {list.status === 'ok' && list.data.truncated && (
          <p class="notice notice-warn">Only the loaded portion is shown: the console reads at most 10,000 MCP upstreams.</p>
        )}
        <Show load={list} label="Loading MCP upstreams" retry={reload}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No MCP upstreams yet. Register one below.</p>
              </Empty>
            ) : (
              <DataTable
                label="MCP upstreams table"
                rows={page.items}
                rowKey={(u) => u.id}
                columns={[
                  {
                    label: 'Upstream',
                    head: true,
                    cell: (u) => (
                      <>
                        {u.display_name} <code class="dim">{u.id}</code>
                      </>
                    ),
                  },
                  { label: 'Endpoint', wrap: true, cell: (u) => <code>{u.endpoint_url}</code> },
                  { label: 'Auth', cell: (u) => <AuthCell u={u} /> },
                  { label: 'Network', cell: (u) => (u.allow_private_network ? 'Private allowed' : 'Public https only') },
                  {
                    label: 'Status',
                    cell: (u) =>
                      u.enabled ? <span class="badge badge-ok">On</span> : <span class="badge badge-off">Off</span>,
                  },
                  { label: 'Updated', cell: (u) => <Time value={u.updated_at} /> },
                  {
                    label: 'Actions',
                    actions: true,
                    hiddenLabel: true,
                    cell: (u) => (
                      <span class="actions actions-nowrap">
                        <button
                          type="button"
                          id={editButtonId(u.id)}
                          class="button button-small"
                          onClick={() => {
                            setNotice('');
                            // Already open: keep what is typed there.
                            if (editing?.u.id === u.id) {
                              focusId(EDIT_ID);
                              return;
                            }
                            openedRef.current += 1;
                            showEditor({ n: openedRef.current, u });
                          }}
                        >
                          Edit<span class="visually-hidden"> {u.id}</span>
                        </button>{' '}
                        <DiscoverButton u={u} discovery={discovery} />{' '}
                        <button
                          type="button"
                          class="button button-small button-quiet"
                          aria-expanded={toolsId === u.id}
                          onClick={() => setToolsId(toolsId === u.id ? null : u.id)}
                        >
                          Tools<span class="visually-hidden"> {u.id}</span>
                        </button>{' '}
                        <button
                          type="button"
                          class="button button-small button-quiet"
                          aria-disabled={remove.status === 'pending' || undefined}
                          onClick={() => {
                            if (remove.status === 'pending') return;
                            resetRemove();
                            setNotice('');
                            setDeleting(u);
                          }}
                        >
                          Delete<span class="visually-hidden"> {u.id}</span>
                        </button>
                      </span>
                    ),
                  },
                ]}
              />
            )
          }
        </Show>
      </Section>
      <DiscoveryResult discovery={discovery} rows={rows} />
      {toolsOf && <McpUpstreamTools key={toolsOf.id} u={toolsOf} onChanged={reload} />}
      {editing && (
        <Section title={`Edit ${editing.u.display_name}`} id={EDIT_ID}>
          <UpstreamForm
            key={editing.n}
            existing={editing.u}
            onDone={(u) => {
              if (editingRef.current?.n === editing.n) {
                showEditor(null);
                setNotice(`Saved ${u.id}.`);
              }
              reload();
            }}
            onCancel={() => cancelEdit(editing.u.id)}
          />
        </Section>
      )}
      <details class="disclosure">
        <summary>Register an MCP upstream</summary>
        <Announce key={created.n} text={created.text} />
        <UpstreamForm
          key={`form-${created.n}`}
          onDone={(u) => {
            setCreated((c) => ({ n: c.n + 1, text: `Registered ${u.id}. The list is in ID order.` }));
            reload();
          }}
        />
      </details>
      <Dialog
        open={deleting != null}
        title="Delete MCP upstream"
        onClose={() => {
          setDeleting(null);
          // A delete still running when the dialog closes reports above the list instead.
          if (remove.status !== 'pending') resetRemove();
          if (afterCloseRef.current) setNotice(afterCloseRef.current);
          afterCloseRef.current = '';
        }}
      >
        {deleting && (
          <form
            class="form"
            onSubmit={(e) => {
              e.preventDefault();
              void runRemove(deleting);
            }}
          >
            <p>
              Delete <strong>{deleting.display_name}</strong> (<code>{deleting.id}</code>)? This removes the record and cannot be
              undone.
            </p>
            <ActionStatus state={remove} pending="Deleting" />
            <div class="form-actions">
              <SubmitButton busy={remove.status === 'pending'} class="button button-danger">
                Delete upstream
              </SubmitButton>
              <button type="button" class="button" data-autofocus onClick={() => setDeleting(null)}>
                Cancel
              </button>
            </div>
          </form>
        )}
      </Dialog>
    </Page>
  );
}

const draftOf = (form: HTMLFormElement, kind: UpstreamAuthKind, secret: string): UpstreamDraft => {
  const f = new FormData(form);
  const text = (name: string) => String(f.get(name) ?? '');
  return {
    id: text('id'),
    display_name: text('display_name'),
    endpoint_url: text('endpoint_url'),
    kind,
    secret,
    allow_private_network: f.get('allow_private_network') === 'on',
  };
};

/** Register or edit one record. The inputs keep what was typed when a save is refused. */
function UpstreamForm({
  existing,
  onDone,
  onCancel,
}: {
  existing?: McpUpstream;
  onDone: (u: McpUpstream) => void;
  onCancel?: () => void;
}) {
  const formId = useId();
  const [kind, setKind] = useState<UpstreamAuthKind>(existing?.auth.kind ?? 'none');
  // Held here so it survives a switch to None and back; None never sends it.
  const [secret, setSecret] = useState('');
  const [problem, setProblem] = useState<Problem | null>(null);
  const [state, run, reset] = useAction(
    (body: Record<string, unknown>) =>
      existing
        ? request<McpUpstream>(onePath(existing.id), { method: 'PATCH', body })
        : request<McpUpstream>(PATH, { method: 'POST', body }),
    onDone,
  );
  const busy = state.status === 'pending';
  const storedBearer = existing?.auth.kind === 'bearer' ? existing.auth.secret : null;

  const submit = (form: HTMLFormElement) => {
    if (busy) return;
    const draft = draftOf(form, kind, secret);
    const built = existing ? patchUpstreamBody(existing, draft) : createUpstreamBody(draft);
    if ('problem' in built) {
      reset();
      setProblem(built);
      return;
    }
    setProblem(null);
    void run(built.body);
  };

  const fields = useFieldFeedback(state);
  const secretProblem = problem?.field === SECRET_FIELD ? problem.problem : '';
  const formProblem = problem?.field === '' ? problem.problem : '';
  const inline = [
    'display_name',
    'endpoint_url',
    '/auth/kind',
    ...(existing ? [] : ['id']),
    ...(kind === 'bearer' ? [SECRET_FIELD] : []),
  ];
  return (
    <form
      class="form"
      aria-describedby={formProblem ? `${formId}-problem` : undefined}
      onSubmit={(e) => {
        e.preventDefault();
        submit(e.currentTarget);
      }}
    >
      {existing ? (
        <p class="small">
          ID <code>{existing.id}</code>. The ID is fixed once registered.
        </p>
      ) : (
        <label class="field">
          <span>Upstream ID</span>
          <input
            {...fields.props('id', `${formId}-id-help`)}
            name="id"
            required
            pattern="[a-z][a-z0-9\-]{1,39}"
            autocomplete="off"
            spellcheck={false}
          />
          <small id={`${formId}-id-help`}>
            2 to 40 lowercase letters, digits and hyphens, starting with a letter. It cannot be changed later.
          </small>
          {fields.error('id')}
        </label>
      )}
      <label class="field">
        <span>Name</span>
        <input
          {...fields.props('display_name')}
          name="display_name"
          required
          maxLength={200}
          autocomplete="off"
          defaultValue={existing?.display_name ?? ''}
        />
        {fields.error('display_name')}
      </label>
      <label class="field">
        <span>Endpoint URL</span>
        <input
          {...fields.props('endpoint_url', `${formId}-url-help`)}
          name="endpoint_url"
          type="url"
          required
          autocomplete="off"
          spellcheck={false}
          placeholder="https://mcp.example.com/mcp"
          defaultValue={existing?.endpoint_url ?? ''}
        />
        <small id={`${formId}-url-help`}>
          Must be https unless private network addresses are allowed. Bearer auth over http works only for a loopback IP address.
          No credentials, query or fragment.{existing && ' Changing it clears every tool approval; sync and approve again.'}
        </small>
        {fields.error('endpoint_url')}
      </label>
      <fieldset class="field">
        <legend>Auth</legend>
        <label class="field">
          <span>Kind</span>
          <select
            {...fields.props('/auth/kind')}
            name="auth_kind"
            value={kind}
            onChange={(e) => {
              setKind(e.currentTarget.value as UpstreamAuthKind);
              setProblem(null);
            }}
          >
            <option value="none">None</option>
            <option value="bearer">Bearer token</option>
          </select>
          {fields.error('/auth/kind')}
        </label>
        {kind === 'bearer' && (
          <label class="field">
            <span>Bearer reference{storedBearer ? ' (optional)' : ''}</span>
            <input
              {...(secretProblem
                ? fieldProps(secretProblem, `${formId}-secret-problem`, `${formId}-secret-help`)
                : fields.props(SECRET_FIELD, `${formId}-secret-help`))}
              name="secret"
              value={secret}
              onInput={(e) => setSecret(e.currentTarget.value)}
              required={!storedBearer}
              autocomplete="off"
              spellcheck={false}
              placeholder="env:KUROKEEP_CONN_NAME"
            />
            <small id={`${formId}-secret-help`}>
              Where the server reads the token, not the token itself: <code>env:KUROKEEP_CONN_&lt;NAME&gt;</code> or a{' '}
              <code>file:</code> path in its connections directory.
              {storedBearer && <> Current reference: {storedBearer.set ? 'Set' : 'Unset'}. Leave empty to keep it.</>}
            </small>
            <FieldError id={`${formId}-secret-problem`} message={secretProblem} />
            {fields.error(SECRET_FIELD)}
          </label>
        )}
      </fieldset>
      <label class="check">
        <input
          type="checkbox"
          name="allow_private_network"
          defaultChecked={existing?.allow_private_network ?? false}
          aria-describedby={`${formId}-private`}
        />
        <span>Allow private network addresses</span>
      </label>
      <p id={`${formId}-private`} class="small">
        Accepts an endpoint on this machine or a private network, over http or https. Link-local and cloud metadata addresses are
        always refused.
      </p>
      {formProblem && (
        <p id={`${formId}-problem`} class="field-error" role="alert">
          {formProblem}
        </p>
      )}
      <ActionStatus state={state} inline={inline} pending="Saving" />
      <div class="form-actions">
        <SubmitButton busy={busy}>{existing ? 'Save changes' : 'Register upstream'}</SubmitButton>
        {onCancel && (
          <button type="button" class="button" onClick={onCancel}>
            Cancel
          </button>
        )}
      </div>
    </form>
  );
}
