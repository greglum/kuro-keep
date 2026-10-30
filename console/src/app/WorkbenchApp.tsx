/**
 * App mode: the governed Workbench. Shows only the resources and operations the server says this
 * person may use through this app. Every run is still authorized on the server.
 */
import { useRef, useState } from 'preact/hooks';
import { mutationHeaders, request, runtime, setCsrfToken, signInUrl, signOutPath } from '../lib/api.ts';
import { useLoad } from '../lib/hooks.ts';
import type { AppInfo } from '../lib/types.ts';
import { ErrorNotice, Loading } from '../components/State.tsx';
import { SqlPanel } from './SqlPanel.tsx';
import { SearchPanel } from './SearchPanel.tsx';
import { GeneratePanel } from './GeneratePanel.tsx';
import { AnswerPanel } from './AnswerPanel.tsx';

const TABS = [
  { id: 'answer', label: 'Answer with sources' },
  { id: 'sql', label: 'SQL' },
  { id: 'search', label: 'Search' },
  { id: 'generate', label: 'Generate' },
] as const;
type TabId = (typeof TABS)[number]['id'];

async function signOut() {
  try {
    await fetch(signOutPath(), { method: 'POST', credentials: 'same-origin', headers: mutationHeaders() });
  } finally {
    location.reload();
  }
}

export function WorkbenchApp() {
  const [info] = useLoad('app', async (signal) => {
    const r = await request<AppInfo>('/app', { signal });
    if (r.data.csrf_token) setCsrfToken(r.data.csrf_token);
    return r;
  });
  const [tab, setTab] = useState<TabId>('answer');
  const tabRefs = useRef<Record<string, HTMLButtonElement | null>>({});

  if (info.status === 'loading')
    return (
      <main class="solo">
        <Loading label="Checking your session" />
      </main>
    );
  if (info.status === 'error')
    return (
      <main id="main" class="solo">
        <h1>Workbench</h1>
        {info.error.kind === 'unauthenticated' ? (
          <div class="notice">
            <p>Sign in to use the Workbench. Only people an operator has granted access can run anything here.</p>
            <a class="button button-primary" href={signInUrl()}>
              Sign in
            </a>
          </div>
        ) : (
          <ErrorNotice error={info.error} />
        )}
      </main>
    );

  const app = info.data;
  const management = runtime().managementOrigin;
  const onKey = (e: KeyboardEvent, i: number) => {
    const delta = e.key === 'ArrowRight' ? 1 : e.key === 'ArrowLeft' ? -1 : 0;
    let next = delta ? (i + delta + TABS.length) % TABS.length : -1;
    if (e.key === 'Home') next = 0;
    if (e.key === 'End') next = TABS.length - 1;
    const t = TABS[next];
    if (!t) return;
    e.preventDefault();
    setTab(t.id);
    tabRefs.current[t.id]?.focus();
  };

  return (
    <>
      <a class="skip" href="#main">
        Skip to content
      </a>
      <header class="topbar tone-stage">
        <span class="brand">{app.app.display_name}</span>
        {app.release && (
          <span class="release-tag">
            Release <code>{app.release}</code>
          </span>
        )}
        <div class="who">
          {app.principal && <span class="who-name">{app.principal.display_name || 'Signed in'}</span>}
          {management && (
            <a class="button button-quiet" href={`${management}/`}>
              Operator console
            </a>
          )}
          {app.principal && (
            <button type="button" class="button button-quiet" onClick={() => void signOut()}>
              Sign out
            </button>
          )}
        </div>
      </header>
      <main id="main" class="sheet" tabIndex={-1}>
        <header class="page-head">
          <h1>Workbench</h1>
          <p class="page-intro">
            Run the SQL operations, corpus searches and model calls you have been granted. Each result shows its request ID, and
            paid calls show their billing state.
          </p>
        </header>
        {app.resources.length === 0 ? (
          <div class="state state-empty">
            <p>No resources are granted to you through this app. An operator can add the grants.</p>
          </div>
        ) : (
          <>
            <div>
              <div class="tabs" role="tablist" aria-label="Workbench tools">
                {TABS.map((t, i) => (
                  <button
                    key={t.id}
                    ref={(el) => {
                      tabRefs.current[t.id] = el;
                    }}
                    type="button"
                    role="tab"
                    id={`tab-${t.id}`}
                    aria-controls={`panel-${t.id}`}
                    aria-selected={tab === t.id}
                    tabIndex={tab === t.id ? 0 : -1}
                    onClick={() => setTab(t.id)}
                    onKeyDown={(e) => onKey(e, i)}
                  >
                    {t.label}
                  </button>
                ))}
              </div>
            </div>
            {TABS.map((t) => (
              <section
                key={t.id}
                id={`panel-${t.id}`}
                role="tabpanel"
                aria-labelledby={`tab-${t.id}`}
                hidden={tab !== t.id}
                class="tabpanel"
              >
                {t.id === 'sql' && <SqlPanel resources={app.resources} />}
                {t.id === 'search' && <SearchPanel resources={app.resources} />}
                {t.id === 'generate' && <GeneratePanel resources={app.resources} />}
                {t.id === 'answer' && <AnswerPanel resources={app.resources} />}
              </section>
            ))}
          </>
        )}
      </main>
    </>
  );
}
