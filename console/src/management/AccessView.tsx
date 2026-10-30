/**
 * Access: principals and the grants that authorize work. A resource operation needs all three:
 * the user's app access, the app's resource grant and the user's resource grant. Corpus grants
 * narrow vector search to named corpora.
 */
import { request, type Page as ListPage } from '../lib/api.ts';
import { when } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { App, Principal, Resource } from '../lib/types.ts';
import { Page, Section, SubNav } from '../components/Page.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { GrantsSection, type Options } from './Grants.tsx';

const SECTIONS = [
  { id: 'principals', label: 'People' },
  { id: 'user_app', label: 'App access' },
  { id: 'app_resource', label: 'App resources' },
  { id: 'user_resource', label: 'User resources' },
  { id: 'publisher', label: 'Publishers' },
  { id: 'corpus', label: 'Corpus grants' },
];

export function AccessView({ route }: { route: string[] }) {
  const section = SECTIONS.find((s) => s.id === route[0]) ?? SECTIONS[0];
  const [options] = useLoad('access-options', async (signal) => {
    const [p, a, r] = await Promise.all([
      request<ListPage<Principal>>('/admin/principals', { signal, query: { limit: 200 } }),
      request<ListPage<App>>('/admin/apps', { signal, query: { limit: 200 } }),
      request<ListPage<Resource>>('/admin/resources', { signal, query: { limit: 200 } }),
    ]);
    const data: Options = { principals: p.data.items, apps: a.data.items, resources: r.data.items };
    return { data, requestId: p.requestId };
  });
  if (!section) return null;
  return (
    <Page
      title="Access"
      intro={
        <p>
          Work on a resource needs three grants at once: the person can use the app, the app can use the resource, and the person
          can use the resource. Removing any one stops the next request.
        </p>
      }
    >
      <SubNav label="Access sections" base="access" current={section.id} items={SECTIONS} />
      {section.id === 'principals' ? (
        <Principals />
      ) : (
        <Show load={options} label="Loading people, apps and resources">
          {(opts) => <GrantsSection key={section.id} type={section.id} title={section.label} options={opts} />}
        </Show>
      )}
    </Page>
  );
}

function Principals() {
  const [list, reload] = useLoad('principals', (signal) =>
    request<ListPage<Principal>>('/admin/principals', { signal, query: { limit: 200 } }),
  );
  const [state, run] = useAction(
    (id: string, is_operator: boolean) =>
      request<Principal>(`/admin/principals/${encodeURIComponent(id)}`, { method: 'PATCH', body: { is_operator } }),
    reload,
  );
  return (
    <Section title="People">
      <p class="small">
        People appear here after their first sign-in. Identity is the issuer and subject; email is display only.
      </p>
      <ActionStatus state={state} pending="Saving" />
      <Show load={list} label="Loading people">
        {(page) =>
          page.items.length === 0 ? (
            <Empty>
              <p>No one has signed in yet.</p>
            </Empty>
          ) : (
            <div class="table-wrap" role="region" aria-label="People table" tabIndex={0}>
              <table>
                <thead>
                  <tr>
                    <th scope="col">Person</th>
                    <th scope="col">Subject</th>
                    <th scope="col">Last sign-in</th>
                    <th scope="col">Operator</th>
                  </tr>
                </thead>
                <tbody>
                  {page.items.map((p) => (
                    <tr key={p.id}>
                      <th scope="row">{p.display_name || <span class="dim">No name</span>}</th>
                      <td>
                        <code>{p.subject}</code> <span class="dim">at {p.issuer}</span>
                      </td>
                      <td>{when(p.last_login_at)}</td>
                      <td class="actions">
                        <span>{p.is_operator ? 'Yes' : 'No'}</span>
                        <button
                          type="button"
                          class="button button-small"
                          disabled={state.status === 'pending'}
                          onClick={() => void run(p.id, !p.is_operator)}
                        >
                          {p.is_operator ? 'Remove operator' : 'Make operator'}
                          <span class="visually-hidden"> {p.display_name || p.subject}</span>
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
  );
}
