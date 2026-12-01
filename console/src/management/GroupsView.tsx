/**
 * Group/team RBAC management: create and delete groups, manage manual memberships alongside
 * OIDC-synced rows, and grant app or resource access to a group.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { manyIssuers, personLabel } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { hasControlChar, VALID_ID } from '../lib/validate.ts';
import type { Group, GroupMember, Operation } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { InlineConfirm, SubmitButton, Time } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import { ActionStatus, Empty, ErrorNotice, Loading, Show, useFieldFeedback } from '../components/State.tsx';
import {
  emptyMoreSlice,
  GROUPS_PAGE_LIMIT,
  loadingMoreSlice,
  MEMBERS_PAGE_LIMIT,
  pagerStatusText,
  PageTracker,
  resolvePagedLoad,
  type MoreSlice,
  type PagedData,
} from './groupsPaging.ts';
import { operationsOf } from './grantPlan.ts';
import type { Options } from './GrantForm.tsx';

const groupKeyOf = (g: Group) => g.id;
const memberKeyOf = (m: GroupMember) => m.principal_id;

function useAppendingPages<T>(key: string, path: string | null, limit: number, keyOf: (item: T) => string) {
  const [tracker] = useState(() => new PageTracker<T>());
  const loadMoreRef = useRef<HTMLButtonElement>(null);
  const refreshRef = useRef<HTMLButtonElement>(null);
  const focusRef = useRef(false);
  const [more, setMore] = useState<MoreSlice<T>>(() => emptyMoreSlice(key));

  useEffect(() => {
    tracker.reset(key);
    focusRef.current = false;
    setMore((cur) => (cur.key === key ? cur : emptyMoreSlice(key)));
    return () => tracker.abort();
  }, [key, tracker]);

  const [rawLoad, rawReload] = useLoad<PagedData<T>>(key, (s) => tracker.loadInitial(key, path, limit, keyOf, s));

  const reload = () => {
    tracker.abort();
    focusRef.current = false;
    setMore((cur) => (cur.status === 'loading' ? { ...cur, status: 'idle' } : cur));
    rawReload();
  };

  const load = resolvePagedLoad(rawLoad, more, key);
  const slice = load.status === 'ok' ? load.data : null;
  const nextCursor = slice?.nextCursor ?? null;
  const status = slice?.status;

  useEffect(() => {
    if (!focusRef.current || status === 'loading') return;
    if (nextCursor === null && !loadMoreRef.current) {
      focusRef.current = false;
      const active = document.activeElement;
      if (!active || active === document.body) refreshRef.current?.focus({ preventScroll: true });
    } else if (nextCursor !== null || status === 'error') {
      focusRef.current = false;
    }
  }, [nextCursor, status]);

  const loadMore = (cur: MoreSlice<T>) => {
    if (!path || cur.status === 'loading' || cur.nextCursor === null) return;
    focusRef.current = document.activeElement === loadMoreRef.current;
    setMore(loadingMoreSlice(cur));
    void tracker.loadMore(cur, path, limit, keyOf, (next) => {
      const active = document.activeElement;
      if (active === loadMoreRef.current) focusRef.current = true;
      else if (active && active !== document.body) focusRef.current = false;
      setMore(next);
    });
  };

  const pager = (noun: string, plural: string, row: MoreSlice<T>) => {
    const busy = row.status === 'loading';
    return (
      <>
        <div class="form-actions pager">
          {row.nextCursor !== null && (
            <button ref={loadMoreRef} type="button" class="button button-small" aria-disabled={busy || undefined} onClick={() => loadMore(row)}>
              Load more {plural}
            </button>
          )}
          <button ref={refreshRef} type="button" class="button button-small button-quiet" onClick={reload}>
            Refresh {plural}
          </button>
        </div>
        <span class="visually-hidden" role="status">{pagerStatusText(noun, plural, row.items.length, row.lastAdded)}</span>
        {busy && <Loading label={`Loading more ${plural}`} />}
        {row.status === 'error' && row.error && <ErrorNotice error={row.error} retry={() => loadMore(row)} />}
      </>
    );
  };

  return { load, reload, pager };
}

export function GroupsView({ options, onGrantChange }: { options: Options; onGrantChange: () => void }) {
  const [groupId, setGroupId] = useState('');
  const [displayName, setDisplayName] = useState('');
  const [selectedId, setSelectedId] = useState('');
  const [memberId, setMemberId] = useState('');
  const [addMemberGroup, setAddMemberGroup] = useState('');
  const [removeMemberGroup, setRemoveMemberGroup] = useState('');
  const [grantGroup, setGrantGroup] = useState('');
  const [grantAppId, setGrantAppId] = useState(options.apps[0]?.id ?? '');
  const [grantResourceId, setGrantResourceId] = useState(options.resources[0]?.id ?? '');
  const [grantOp, setGrantOp] = useState('');

  const { load: groups, reload: reloadGroups, pager: groupsPager } = useAppendingPages<Group>(
    'groups',
    '/admin/groups',
    GROUPS_PAGE_LIMIT,
    groupKeyOf,
  );

  const { load: members, reload: reloadMembers, pager: membersPager } = useAppendingPages<GroupMember>(
    selectedId === '' ? 'group-members:empty' : `group-members:id:${selectedId}`,
    selectedId ? `/admin/groups/${encodeURIComponent(selectedId)}/members` : null,
    MEMBERS_PAGE_LIMIT,
    memberKeyOf,
  );

  const [createState, createGroup, resetCreate] = useAction(
    (body: { id: string; display_name: string }) =>
      request<Group>('/admin/groups', { method: 'POST', body }).then((r) => {
        setSelectedId(r.data.id);
        setGroupId('');
        setDisplayName('');
        return r;
      }),
    reloadGroups,
  );

  const [deleteState, deleteGroup] = useAction(
    (id: string) =>
      request(`/admin/groups/${encodeURIComponent(id)}`, { method: 'DELETE' }).then((r) => {
        setSelectedId((cur) => (cur === id ? '' : cur));
        return r;
      }),
    () => {
      reloadGroups();
      onGrantChange();
    },
  );

  const [addMemberState, addMember, resetAddMember] = useAction(
    (body: { groupId: string; principalId: string }) => {
      setAddMemberGroup(body.groupId);
      return request(`/admin/groups/${encodeURIComponent(body.groupId)}/members`, {
        method: 'POST',
        body: { principal_id: body.principalId },
      });
    },
    () => {
      setMemberId('');
      reloadMembers();
      reloadGroups();
    },
  );

  const [removeMemberState, removeMember] = useAction(
    (body: { groupId: string; principalId: string }) => {
      setRemoveMemberGroup(body.groupId);
      return request(`/admin/groups/${encodeURIComponent(body.groupId)}/members/${encodeURIComponent(body.principalId)}`, {
        method: 'DELETE',
      });
    },
    () => {
      reloadMembers();
      reloadGroups();
    },
  );

  const [grantState, addGrant, resetGrant] = useAction(
    (body: Record<string, unknown>) => {
      setGrantGroup(typeof body.group_id === 'string' ? body.group_id : '');
      return request('/admin/grants', { method: 'POST', body });
    },
    onGrantChange,
  );

  const fields = useFieldFeedback(createState);
  const cleanId = groupId.trim();
  const cleanName = displayName.trim();
  const createValid =
    VALID_ID.test(cleanId) && cleanName.length >= 1 && cleanName.length <= 200 && !hasControlChar(cleanName);

  const many = manyIssuers(options.principals);
  const chosenResource = options.resources.find((r) => r.id === grantResourceId);
  const resourceOps = operationsOf(chosenResource);
  const activeOp: Operation | undefined = resourceOps.includes(grantOp as Operation)
    ? (grantOp as Operation)
    : resourceOps[0];

  return (
    <>
      <Section title="Create group">
        <form
          class="form"
          onSubmit={(e) => {
            e.preventDefault();
            if (createValid) void createGroup({ id: cleanId, display_name: cleanName });
          }}
          onChange={() => {
            if (createState.status !== 'pending') resetCreate();
          }}
        >
          <p class="small">
            Group grants satisfy the user side of the three-way check. Removing a member or deleting a group revokes access on the
            next request.
          </p>
          <div class="form-row">
            <label class="field">
              <span>Group ID</span>
              <input
                {...fields.props('id')}
                type="text"
                placeholder="analytics-team"
                pattern="[a-z][a-z0-9\-]{1,39}"
                value={groupId}
                onInput={(e) => setGroupId(e.currentTarget.value)}
                required
              />
              {fields.error('id')}
            </label>
            <label class="field">
              <span>Display name</span>
              <input
                {...fields.props('display_name')}
                type="text"
                maxLength={200}
                placeholder="Analytics team"
                value={displayName}
                onInput={(e) => setDisplayName(e.currentTarget.value)}
                required
              />
              {fields.error('display_name')}
            </label>
          </div>
          {!createValid && (cleanId !== '' || cleanName !== '') && (
            <p class="small">ID must match lowercase letters, digits, and hyphens (2 to 40 characters).</p>
          )}
          <div class="form-actions">
            <SubmitButton busy={createState.status === 'pending'} disabled={!createValid}>
              Create group
            </SubmitButton>
          </div>
          <ActionStatus state={createState} inline={['id', 'display_name']} pending="Creating group" success={() => <p>Created group.</p>} />
        </form>
      </Section>

      <Section title="Groups" panel={false}>
        <ActionStatus state={deleteState} pending="Deleting group" />
        <Show load={groups} label="Loading groups" retry={reloadGroups}>
          {(slice) => (
            <>
              {slice.items.length === 0 ? (
                <Empty>
                  <p>No groups created yet.</p>
                </Empty>
              ) : (
                <DataTable
                  label="Groups table"
                  rows={slice.items}
                  rowKey={groupKeyOf}
                  columns={[
                    {
                      label: 'Group',
                      head: true,
                      cell: (g) => (
                        <>
                          {g.display_name} <code>{g.id}</code>
                        </>
                      ),
                    },
                    { label: 'Members', cell: (g) => String(g.member_count ?? 0) },
                    {
                      label: 'Created',
                      cell: (g) => (g.created_at ? <Time value={g.created_at} /> : <span class="dim">Unknown</span>),
                    },
                    {
                      label: 'Actions',
                      actions: true,
                      hiddenLabel: true,
                      cell: (g) => (
                        <span class="actions">
                          <button
                            type="button"
                            class="button button-small"
                            aria-pressed={selectedId === g.id}
                            onClick={() => {
                              setSelectedId(selectedId === g.id ? '' : g.id);
                              setMemberId('');
                              if (addMemberState.status !== 'pending') resetAddMember();
                              if (grantState.status !== 'pending') resetGrant();
                            }}
                          >
                            {selectedId === g.id ? 'Hide' : 'Manage'}
                            <span class="visually-hidden"> {g.id}</span>
                          </button>
                          <InlineConfirm
                            label={
                              <>
                                Delete<span class="visually-hidden"> {g.id}</span>
                              </>
                            }
                            confirm="Delete group"
                            busy={deleteState.status === 'pending'}
                            onConfirm={() => void deleteGroup(g.id)}
                          >
                            Deletes {g.id}, all memberships, and all grants for this group.
                          </InlineConfirm>
                        </span>
                      ),
                    },
                  ]}
                />
              )}
              {groupsPager('group', 'groups', slice)}
            </>
          )}
        </Show>
      </Section>

      {selectedId && (
        <Section title={`Manage group ${selectedId}`}>
          <div class="stack">
            <h3>Members</h3>
            <form
              class="form"
              onSubmit={(e) => {
                e.preventDefault();
                if (memberId) void addMember({ groupId: selectedId, principalId: memberId });
              }}
              onChange={() => {
                if (addMemberState.status !== 'pending') resetAddMember();
              }}
            >
              <div class="form-row">
                <label class="field">
                  <span>Add person</span>
                  <select value={memberId} onChange={(e) => setMemberId(e.currentTarget.value)} required>
                    <option value="">Choose a person</option>
                    {options.principals.map((p) => (
                      <option key={p.id} value={p.id}>
                        {personLabel(p, many)}
                      </option>
                    ))}
                  </select>
                </label>
              </div>
              <div class="form-actions">
                <SubmitButton busy={addMemberState.status === 'pending'} disabled={!memberId}>
                  Add member
                </SubmitButton>
              </div>
              {addMemberGroup === selectedId && (
                <ActionStatus state={addMemberState} pending="Adding member" success={() => <p>Added member.</p>} />
              )}
            </form>
            {removeMemberGroup === selectedId && <ActionStatus state={removeMemberState} pending="Removing member" />}
            <Show load={members} label="Loading members" retry={reloadMembers}>
              {(slice) => (
                <>
                  {slice.items.length === 0 ? (
                    <Empty>
                      <p>No members in {selectedId} yet.</p>
                    </Empty>
                  ) : (
                    <DataTable
                      label={`Members of ${selectedId}`}
                      rows={slice.items}
                      rowKey={memberKeyOf}
                      columns={[
                        {
                          label: 'Person',
                          head: true,
                          cell: (m) => (m.display_name ? `${m.subject} · ${m.display_name}` : m.subject),
                        },
                        {
                          label: 'Source',
                          cell: (m) => <span class="badge">{m.source === 'oidc' ? 'OIDC' : 'Manual'}</span>,
                        },
                        { label: 'Added', cell: (m) => <Time value={m.added_at} /> },
                        {
                          label: 'Actions',
                          actions: true,
                          hiddenLabel: true,
                          cell: (m) => (
                            <InlineConfirm
                              label={
                                <>
                                  Remove<span class="visually-hidden"> {m.subject}</span>
                                </>
                              }
                              confirm="Remove member"
                              busy={removeMemberState.status === 'pending'}
                              onConfirm={() => void removeMember({ groupId: selectedId, principalId: m.principal_id })}
                            >
                              Group grants stop applying to {m.subject} immediately.
                            </InlineConfirm>
                          ),
                        },
                      ]}
                    />
                  )}
                  {membersPager('member', 'members', slice)}
                </>
              )}
            </Show>

            <div class="card-form stack">
              <h3>Grant access to {selectedId}</h3>
              <div class="form-grid form-grid-top">
            <form
              class="form"
              onSubmit={(e) => {
                e.preventDefault();
                if (grantAppId) void addGrant({ type: 'group_app', group_id: selectedId, app_id: grantAppId });
              }}
              onChange={() => {
                if (grantState.status !== 'pending') resetGrant();
              }}
            >
              <label class="field">
                <span>Grant app access</span>
                <select value={grantAppId} onChange={(e) => setGrantAppId(e.currentTarget.value)} required>
                  <option value="">Choose an app</option>
                  {options.apps.map((a) => (
                    <option key={a.id} value={a.id}>
                      {a.display_name} ({a.id})
                    </option>
                  ))}
                </select>
              </label>
              <div class="form-actions">
                <SubmitButton busy={grantState.status === 'pending'} disabled={!grantAppId}>
                  Grant app
                </SubmitButton>
              </div>
            </form>

            <form
              class="form"
              onSubmit={(e) => {
                e.preventDefault();
                if (grantResourceId && activeOp) {
                  void addGrant({
                    type: 'group_resource',
                    group_id: selectedId,
                    resource_id: grantResourceId,
                    operation: activeOp,
                  });
                }
              }}
              onChange={() => {
                if (grantState.status !== 'pending') resetGrant();
              }}
            >
              <label class="field">
                <span>Grant resource operation</span>
                <select value={grantResourceId} onChange={(e) => setGrantResourceId(e.currentTarget.value)} required>
                  <option value="">Choose a resource</option>
                  {options.resources.map((r) => (
                    <option key={r.id} value={r.id}>
                      {r.display_name} ({r.kind.toUpperCase()})
                    </option>
                  ))}
                </select>
              </label>
              <label class="field">
                <span>Operation</span>
                <select value={activeOp ?? ''} onChange={(e) => setGrantOp(e.currentTarget.value)} required>
                  {resourceOps.map((o) => (
                    <option key={o} value={o}>
                      {o}
                    </option>
                  ))}
                </select>
              </label>
              <div class="form-actions">
                <SubmitButton busy={grantState.status === 'pending'} disabled={!grantResourceId || !activeOp}>
                  Grant operation
                </SubmitButton>
              </div>
            </form>
              </div>
              {grantGroup === selectedId && (
                <ActionStatus state={grantState} pending="Granting" success={() => <p>Saved group grant.</p>} />
              )}
            </div>
          </div>
        </Section>
      )}
    </>
  );
}
