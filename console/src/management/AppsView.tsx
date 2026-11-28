import { useRef } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import type { App, Me } from '../lib/types.ts';
import { Page, Section } from '../components/Page.tsx';
import { InlineConfirm, SubmitButton } from '../components/Controls.tsx';
import { DataTable } from '../components/Table.tsx';
import {
  ActionStatus,
  Empty,
  ErrorNotice,
  FieldError,
  fieldError,
  fieldFix,
  fieldProps,
  Loading,
  Show,
} from '../components/State.tsx';
import { ReleasesPanel } from './Releases.tsx';
import { appPresence } from './releaseStatus.ts';

export function AppsView({ me, route }: { me: Me; route: string[] }) {
  const appId = route[0];
  if (appId) return <AppDetail key={appId} me={me} appId={appId} />;
  return me.is_operator ? <AppList /> : <PublisherList apps={me.publisher_apps} />;
}

function PublisherList({ apps }: { apps: string[] }) {
  return (
    <Page title="Your apps" intro={<p>Upload, activate and roll back releases for these apps.</p>}>
      <ul class="rows rows-panel">
        {apps.map((id) => (
          <li key={id}>
            <a class="row-main" href={href('apps', id)}>
              <span class="row-title">{id}</span>
              <span class="row-sub">Releases and previews</span>
            </a>
          </li>
        ))}
      </ul>
    </Page>
  );
}

const visibility = (a: App) => (a.asset_visibility === 'public' ? 'Public' : 'Signed-in users with access');

function AppList() {
  const [apps, reload] = useLoad('apps', (signal) => requestAll<App>('/admin/apps', { signal }));
  return (
    <Page title="Apps" intro={<p>Each app has its own origin, releases and grants.</p>}>
      <Section title="Registered apps" panel={false}>
        <Show load={apps} label="Loading apps" retry={reload}>
          {(page) =>
            page.items.length === 0 ? (
              <Empty>
                <p>No apps yet. Register one below, then upload its first release.</p>
              </Empty>
            ) : (
              <DataTable
                label="Apps table"
                rows={page.items}
                rowKey={(a) => a.id}
                columns={[
                  {
                    label: 'App',
                    head: true,
                    cell: (a) => (
                      <>
                        <a href={href('apps', a.id)}>{a.display_name}</a> <code class="dim">{a.id}</code>
                      </>
                    ),
                  },
                  {
                    label: 'Live release',
                    cell: (a) => (a.active_release ? <code>{a.active_release}</code> : <span class="dim">None</span>),
                  },
                  { label: 'Files', cell: visibility },
                  {
                    label: 'Status',
                    cell: (a) => (
                      <span class={`badge ${a.enabled ? 'badge-ok' : 'badge-bad'}`}>{a.enabled ? 'Enabled' : 'Disabled'}</span>
                    ),
                  },
                ]}
              />
            )
          }
        </Show>
      </Section>
      <RegisterApp onDone={reload} />
    </Page>
  );
}

function RegisterApp({ onDone }: { onDone: () => void }) {
  const formRef = useRef<HTMLFormElement>(null);
  const [state, run] = useAction(
    (body: { id: string; display_name: string; asset_visibility: string; store_threads: boolean }) =>
      request<App>('/admin/apps', { method: 'POST', body }),
    () => {
      formRef.current?.reset();
      onDone();
    },
  );
  return (
    <details class="disclosure" open={state.status === 'error' || undefined}>
      <summary>Register an app</summary>
      <form
        ref={formRef}
        class="form"
        onSubmit={(e) => {
          e.preventDefault();
          const f = new FormData(e.currentTarget);
          void run({
            id: String(f.get('id') ?? ''),
            display_name: String(f.get('display_name') ?? ''),
            asset_visibility: String(f.get('asset_visibility') ?? 'protected'),
            store_threads: f.get('store_threads') === 'on',
          });
        }}
      >
        <label class="field">
          <span>App ID</span>
          <input
            name="id"
            required
            pattern="[a-z][a-z0-9\-]{1,39}"
            autocomplete="off"
            spellcheck={false}
            {...fieldProps(fieldError(state, 'id'), 'app-new-id-error', 'app-new-id-help')}
          />
          <small id="app-new-id-help">
            Lowercase letters, digits and hyphens. Must match an app origin in the server config.
          </small>
          <FieldError id="app-new-id-error" message={fieldError(state, 'id')} fix={fieldFix(state, 'id')} />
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
        <label class="check">
          <input type="checkbox" name="store_threads" />
          <span>Allow persistent conversation threads (guardrail-redacted, pruned by retention)</span>
        </label>
        <div class="form-actions">
          <SubmitButton busy={state.status === 'pending'}>Register app</SubmitButton>
        </div>
        <ActionStatus state={state} inline={['id']} pending="Registering" success={(a) => <p>Registered {a.id}.</p>} />
      </form>
    </details>
  );
}

function AppDetail({ me, appId }: { me: Me; appId: string }) {
  const [app, reload] = useLoad(`app-${appId}-${me.is_operator}`, async (signal) => {
    if (!me.is_operator) return { data: null, requestId: '' };
    const page = await requestAll<App>('/admin/apps', { signal });
    return { data: page.data.items.find((a) => a.id === appId) ?? null, requestId: page.requestId };
  });
  const [toggle, runToggle] = useAction(
    (body: { enabled?: boolean; store_threads?: boolean }) =>
      request<App>(`/admin/apps/${encodeURIComponent(appId)}`, { method: 'PATCH', body }),
    reload,
  );
  const a = app.status === 'ok' ? app.data : null;
  const { known, missing } = appPresence(me, appId, app);
  return (
    <Page
      title={a?.display_name ?? appId}
      back={{ href: href('apps'), label: me.is_operator ? 'Apps' : 'Your apps' }}
      intro={
        a ? (
          <p>
            <code>{a.id}</code> · {visibility(a)} ·{' '}
            <span class={`badge ${a.enabled ? 'badge-ok' : 'badge-bad'}`}>{a.enabled ? 'Enabled' : 'Disabled'}</span>{' '}
            <span class={`badge ${a.store_threads ? 'badge-ok' : 'badge-off'}`}>
              {a.store_threads ? 'Threads stored' : 'Threads off'}
            </span>
          </p>
        ) : null
      }
      actions={
        a ? (
          <span class="actions">
            {a.store_threads ? (
              <InlineConfirm
                label="Disable threads"
                confirm="Disable threads"
                busy={toggle.status === 'pending'}
                onConfirm={() => void runToggle({ store_threads: false })}
              >
                New turns stop saving; callers can still delete existing threads.
              </InlineConfirm>
            ) : (
              <button
                type="button"
                class="button button-small"
                disabled={toggle.status === 'pending'}
                onClick={() => void runToggle({ store_threads: true })}
              >
                Enable threads
              </button>
            )}
            {a.enabled ? (
              <InlineConfirm
                label="Disable app"
                confirm="Disable"
                busy={toggle.status === 'pending'}
                onConfirm={() => void runToggle({ enabled: false })}
              >
                Its origin will refuse every request.
              </InlineConfirm>
            ) : (
              <button
                type="button"
                class="button button-small"
                disabled={toggle.status === 'pending'}
                onClick={() => void runToggle({ enabled: true })}
              >
                Enable app
              </button>
            )}
          </span>
        ) : null
      }
    >
      {app.status === 'error' && <ErrorNotice error={app.error} retry={reload} />}
      {toggle.status === 'error' && <ErrorNotice error={toggle.error} />}
      {missing ? (
        <Empty>
          <p>
            {me.is_operator ? 'No app with the ID ' : 'You don’t publish an app with the ID '}
            <code>{appId}</code>
            {me.is_operator ? ' is registered' : ''}. <a href={href('apps')}>See {me.is_operator ? 'all apps' : 'your apps'}</a>.
          </p>
        </Empty>
      ) : app.status === 'loading' && me.is_operator ? (
        <Loading label="Loading app" />
      ) : known ? (
        <ReleasesPanel appId={appId} canPreview={me.is_operator} onLive={reload} />
      ) : null}
    </Page>
  );
}
