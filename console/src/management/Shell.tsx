/**
 * Management mode: the session check, the header, and the view for the current hash route.
 * Views are shown by role, but every action is still checked by the server; hiding a link is
 * a convenience, not the boundary.
 */
import { request, setCsrfToken, signInUrl, signOutPath, mutationHeaders } from '../lib/api.ts';
import { useLoad } from '../lib/hooks.ts';
import { href, useRoute } from '../lib/router.ts';
import type { Me } from '../lib/types.ts';
import { ErrorNotice, Loading } from '../components/State.tsx';
import { AppsView } from './AppsView.tsx';
import { ResourcesView } from './ResourcesView.tsx';
import { AccessView } from './AccessView.tsx';
import { WorkbenchView } from './WorkbenchView.tsx';
import { OperationsView } from './OperationsView.tsx';

const VIEWS = [
  { id: 'apps', label: 'Apps', operatorOnly: false },
  { id: 'resources', label: 'Resources', operatorOnly: true },
  { id: 'access', label: 'Access', operatorOnly: true },
  { id: 'workbench', label: 'Workbench', operatorOnly: true },
  { id: 'operations', label: 'Operations', operatorOnly: true },
] as const;

async function signOut() {
  try {
    await fetch(signOutPath(), { method: 'POST', credentials: 'same-origin', headers: mutationHeaders() });
  } finally {
    location.reload();
  }
}

export function ManagementShell() {
  const [me] = useLoad('me', async (signal) => {
    const r = await request<Me>('/me', { signal });
    setCsrfToken(r.data.csrf_token);
    return r;
  });
  const route = useRoute();

  if (me.status === 'loading') {
    return (
      <main class="solo">
        <Loading label="Checking your session" />
      </main>
    );
  }
  if (me.status === 'error') {
    return (
      <main id="main" class="solo">
        <h1>Middleware console</h1>
        {me.error.kind === 'unauthenticated' ? (
          <div class="notice">
            <p>You are signed out. The console is for operators and app publishers.</p>
            <a class="button button-primary" href={signInUrl()}>
              Sign in
            </a>
          </div>
        ) : (
          <ErrorNotice error={me.error} />
        )}
      </main>
    );
  }

  const session = me.data;
  const allowed = VIEWS.filter((v) => session.is_operator || !v.operatorOnly);
  if (!session.is_operator && session.publisher_apps.length === 0) {
    return (
      <main id="main" class="solo">
        <h1>Middleware console</h1>
        <div class="notice notice-error">
          <p class="notice-title">You don’t have access to this console</p>
          <p>
            You are signed in as {session.principal.display_name || session.principal.subject || session.principal.id}, but you
            are not an operator or a publisher for any app. An operator can grant access.
          </p>
          <button type="button" class="button" onClick={() => void signOut()}>
            Sign out
          </button>
        </div>
      </main>
    );
  }

  const fallback = allowed[0]?.id ?? 'apps';
  const viewId = allowed.some((v) => v.id === route[0]) ? (route[0] as string) : fallback;
  const rest = route.slice(1);

  return (
    <>
      <a class="skip" href="#main">
        Skip to content
      </a>
      <header class="topbar tone-stage">
        <span class="brand">Middleware</span>
        <nav aria-label="Console">
          <ul>
            {allowed.map((v) => (
              <li key={v.id}>
                <a href={href(v.id)} aria-current={v.id === viewId ? 'page' : undefined}>
                  {v.label}
                </a>
              </li>
            ))}
          </ul>
        </nav>
        <div class="who">
          <span class="who-name">
            {session.principal.display_name || session.principal.subject || 'Signed in'}
            {session.is_operator ? ' (operator)' : ' (publisher)'}
          </span>
          <button type="button" class="button button-quiet" onClick={() => void signOut()}>
            Sign out
          </button>
        </div>
      </header>
      <main id="main" class="sheet" tabIndex={-1}>
        {viewId === 'apps' && <AppsView me={session} route={rest} />}
        {viewId === 'resources' && <ResourcesView route={rest} />}
        {viewId === 'access' && <AccessView route={rest} />}
        {viewId === 'workbench' && <WorkbenchView />}
        {viewId === 'operations' && <OperationsView route={rest} />}
      </main>
    </>
  );
}
