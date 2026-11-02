/**
 * Management mode: the session check, the header, and the view for the current hash route.
 * Views are shown by role, but every action is still checked by the server; hiding a link is
 * a convenience, not the boundary.
 */
import {
  ApiError,
  nextCursor,
  request,
  runtime,
  rememberSession,
  setCsrfToken,
  signOut,
  takeEndedSession,
  type Page,
} from '../lib/api.ts';
import { useLoad } from '../lib/hooks.ts';
import { href, useRoute } from '../lib/router.ts';
import type { Me, PaidOperation } from '../lib/types.ts';
import { SkipLink } from '../components/State.tsx';
import { Checking, LoadFailed, NoAccess, Resuming, SignedOut } from '../components/AuthStates.tsx';
import { OverviewView } from './Overview.tsx';
import { AppsView } from './AppsView.tsx';
import { ResourcesView } from './ResourcesView.tsx';
import { AccessView } from './AccessView.tsx';
import { OperationsView } from './OperationsView.tsx';

const PRODUCT = 'Middleware console';
/** The largest page the server sends; the nav count reads one page at most. */
const NAV_LIMIT = 200;

const VIEWS = [
  { id: 'overview', label: 'Overview', operatorOnly: true },
  { id: 'apps', label: 'Apps', operatorOnly: false },
  { id: 'access', label: 'Access', operatorOnly: true },
  { id: 'resources', label: 'Resources', operatorOnly: true },
  { id: 'operations', label: 'Operations', operatorOnly: true },
] as const;

/** Read once per page load: whether a 401 means a session ended here (see takeEndedSession). */
let endedSession = false;

export function ManagementShell() {
  const [me, reload] = useLoad('me', async (signal) => {
    try {
      const r = await request<Me>('/me', { signal });
      setCsrfToken(r.data.csrf_token);
      rememberSession();
      return r;
    } catch (err) {
      if (err instanceof ApiError && err.kind === 'unauthenticated') endedSession = takeEndedSession();
      throw err;
    }
  });
  const route = useRoute();

  if (me.status === 'loading') return <Checking product={PRODUCT} />;
  if (me.status === 'error') {
    if (me.error.kind === 'unauthenticated')
      return endedSession ? (
        <Resuming product={PRODUCT} />
      ) : (
        <SignedOut
          product={PRODUCT}
          line="Publish app releases, decide who can use which data and models, and keep an eye on what it costs."
        />
      );
    return <LoadFailed product={PRODUCT} error={me.error} retry={reload} />;
  }

  const session = me.data;
  if (!session.is_operator && session.publisher_apps.length === 0) {
    return (
      <NoAccess
        product={PRODUCT}
        title="No access yet"
        who={session.principal}
        explain="This console opens once an operator makes you an operator, or a publisher for an app."
        onRecheck={reload}
        requestLink={`${location.origin}${runtime().basePath}${href('access', 'grant', session.principal.id)}`}
      />
    );
  }

  const allowed = VIEWS.filter((v) => session.is_operator || !v.operatorOnly);
  const fallback = allowed[0]?.id ?? 'apps';
  const viewId = allowed.some((v) => v.id === route[0]) ? (route[0] as string) : fallback;
  const rest = route.slice(1);
  const name = session.principal.display_name || session.principal.subject || 'Signed in';
  // The Workbench is an ordinary app on its own origin; operators get a way there.
  const workbench = session.is_operator ? runtime().workbench : null;

  return (
    <>
      <SkipLink />
      <header class="topbar tone-stage">
        <a class="brand" href={href(fallback)}>
          Middleware
        </a>
        {allowed.length > 1 && <MainNav views={allowed} current={viewId} operator={session.is_operator} />}
        <div class="who">
          <span class="who-name" title={name}>
            {name}
          </span>
          <span class="who-role">{session.is_operator ? 'Operator' : 'Publisher'}</span>
          {workbench && (
            <a class="button button-quiet button-small" href={workbench.url} target="_blank" rel="noopener noreferrer">
              Workbench<span class="visually-hidden"> (opens in a new tab)</span>
            </a>
          )}
          <button type="button" class="button button-quiet button-small" onClick={() => void signOut()}>
            Sign out
          </button>
        </div>
      </header>
      <main id="main" class="sheet" tabIndex={-1}>
        {viewId === 'overview' && <OverviewView />}
        {viewId === 'apps' && <AppsView me={session} route={rest} />}
        {viewId === 'resources' && <ResourcesView route={rest} />}
        {viewId === 'access' && <AccessView route={rest} />}
        {viewId === 'operations' && <OperationsView route={rest} />}
      </main>
    </>
  );
}

function MainNav({
  views,
  current,
  operator,
}: {
  views: readonly { id: string; label: string }[];
  current: string;
  operator: boolean;
}) {
  // Unresolved charges are the one thing that needs an operator wherever they are, so the count
  // rides on the Operations link. One bounded request per view change, never a page walk: a full
  // page with a next cursor reads as "200+".
  const [unresolved] = useLoad(`nav-unresolved-${current}`, (signal) =>
    operator
      ? request<Page<PaidOperation>>('/admin/operations', { signal, query: { state: 'unresolved', limit: NAV_LIMIT } })
      : Promise.resolve({ data: { items: [] as PaidOperation[] } as Page<PaidOperation>, requestId: '' }),
  );
  const count = unresolved.status === 'ok' ? unresolved.data.items.length : 0;
  const more = unresolved.status === 'ok' && nextCursor(unresolved.data) !== null;
  return (
    <nav class="mainnav" aria-label="Console">
      <ul>
        {views.map((v) => (
          <li key={v.id}>
            <a href={href(v.id)} aria-current={v.id === current ? 'page' : undefined}>
              {v.label}
              {v.id === 'operations' && count > 0 && (
                <span class="count count-alert">
                  {more ? `${NAV_LIMIT}+` : count}
                  <span class="visually-hidden"> unresolved</span>
                </span>
              )}
            </a>
          </li>
        ))}
      </ul>
    </nav>
  );
}
