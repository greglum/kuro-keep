import { useState } from 'preact/hooks';
import { request, type Page as ListPage } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import type { App, Me } from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { ReleasesPanel } from './Releases.tsx';

export function AppsView({ me, route }: { me: Me; route: string[] }) {
  const appId = route[0];
  if (appId) return <AppDetail me={me} appId={appId} />;
  return me.is_operator ? <AppList /> : <PublisherList apps={me.publisher_apps} />;
}

function PublisherList({ apps }: { apps: string[] }) {
  return (
    <Page title="Apps" intro={<p>Apps you can publish releases for.</p>}>
      <ul class="link-list">
        {apps.map((id) => (
          <li key={id}>
            <a href={href('apps', id)}>{id}</a>
          </li>
        ))}
      </ul>
    </Page>
  );
}

function AppList() {
  const [apps, reload] = useLoad('apps', (signal) => request<ListPage<App>>('/admin/apps', { signal, query: { limit: 200 } }));
  return (
    <Page title="Apps" intro={<p>Each app has its own origin, its own releases, and its own grants.</p>}>
      <Section title="Registered apps">
        <Show load={apps} label="Loading apps">
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No apps yet. Register one below, then upload its first release.</p>
              </Empty>
            ) : (
              <div class="table-wrap" role="region" aria-label="Apps table" tabIndex={0}>
                <table>
                  <thead>
                    <tr>
                      <th scope="col">App</th>
                      <th scope="col">Active release</th>
                      <th scope="col">Assets</th>
                      <th scope="col">Status</th>
                    </tr>
                  </thead>
                  <tbody>
                    {page.items.map((a) => (
                      <tr key={a.id}>
                        <th scope="row">
                          <a href={href('apps', a.id)}>{a.display_name}</a> <code class="dim">{a.id}</code>
                        </th>
                        <td>{a.active_release ? <code>{a.active_release}</code> : <span class="dim">None</span>}</td>
                        <td>{a.asset_visibility === 'public' ? 'Public' : 'Signed-in users with access'}</td>
                        <td>
                          <span class={`badge ${a.enabled ? 'badge-ok' : 'badge-off'}`}>
                            {a.enabled ? 'Enabled' : 'Disabled'}
                          </span>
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
      <RegisterApp onDone={reload} />
    </Page>
  );
}

function RegisterApp({ onDone }: { onDone: () => void }) {
  const [state, run] = useAction(
    (body: { id: string; display_name: string; asset_visibility: string }) =>
      request<App>('/admin/apps', { method: 'POST', body }),
    onDone,
  );
  return (
    <Section title="Register an app">
      <form
        class="form"
        onSubmit={(e) => {
          e.preventDefault();
          const f = new FormData(e.currentTarget);
          void run({
            id: String(f.get('id') ?? ''),
            display_name: String(f.get('display_name') ?? ''),
            asset_visibility: String(f.get('asset_visibility') ?? 'protected'),
          });
        }}
      >
        <label class="field">
          <span>App ID</span>
          <input name="id" required pattern="[a-z][a-z0-9\-]{1,39}" autocomplete="off" spellcheck={false} />
          <small>Lowercase letters, digits and hyphens. Must match an app origin in the server config.</small>
        </label>
        <label class="field">
          <span>Name</span>
          <input name="display_name" required autocomplete="off" />
        </label>
        <label class="field">
          <span>Who can load its files</span>
          <select name="asset_visibility">
            <option value="protected">Signed-in users with access</option>
            <option value="public">Anyone (public website)</option>
          </select>
        </label>
        <div class="form-actions">
          <button class="button button-primary" type="submit" disabled={state.status === 'pending'}>
            Register app
          </button>
        </div>
        <ActionStatus state={state} pending="Registering" success={(a) => <p>Registered {a.id}.</p>} />
      </form>
    </Section>
  );
}

function AppDetail({ me, appId }: { me: Me; appId: string }) {
  const [app, reload] = useLoad(`app-${appId}-${me.is_operator}`, async (signal) => {
    if (!me.is_operator) return { data: null, requestId: '' };
    const page = await request<ListPage<App>>('/admin/apps', { signal, query: { limit: 200 } });
    return { data: page.data.items.find((a) => a.id === appId) ?? null, requestId: page.requestId };
  });
  const [toggle, runToggle] = useAction(
    (enabled: boolean) => request<App>(`/admin/apps/${encodeURIComponent(appId)}`, { method: 'PATCH', body: { enabled } }),
    reload,
  );
  const [version, setVersion] = useState(0);
  return (
    <Page title={`App: ${appId}`} intro={<a href={href('apps')}>All apps</a>}>
      {me.is_operator && (
        <Section title="Settings">
          <Show load={app}>
            {(a) =>
              a ? (
                <div class="row">
                  <p>
                    {a.display_name}.{' '}
                    {a.asset_visibility === 'public' ? 'Files are public.' : 'Files need a session with app access.'}{' '}
                    {a.enabled ? 'Enabled.' : 'Disabled: its origin refuses requests.'}
                  </p>
                  <button
                    type="button"
                    class="button"
                    disabled={toggle.status === 'pending'}
                    onClick={() => void runToggle(!a.enabled)}
                  >
                    {a.enabled ? 'Disable app' : 'Enable app'}
                  </button>
                  <ActionStatus state={toggle} pending="Saving" />
                </div>
              ) : (
                <Empty>
                  <p>No app with this ID is registered.</p>
                </Empty>
              )
            }
          </Show>
        </Section>
      )}
      <ReleasesPanel appId={appId} canPreview={me.is_operator} version={version} onChange={() => setVersion((v) => v + 1)} />
    </Page>
  );
}
