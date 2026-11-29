/**
 * App mode: the governed Workbench. Shows only the tools this person can use through this app,
 * as the server reports them. Every run is still authorized on the server.
 */
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { ApiError, rememberSession, request, runtime, setCsrfToken, signOut, takeEndedSession } from '../lib/api.ts';
import { href } from '../lib/router.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { AppInfo, AppResource } from '../lib/types.ts';
import { InlineConfirm } from '../components/Controls.tsx';
import { ActionStatus, SkipLink } from '../components/State.tsx';
import { Checking, LoadFailed, NoAccess, Resuming, SignedOut } from '../components/AuthStates.tsx';
import { sqlChoices, SqlPanel } from './SqlPanel.tsx';
import { corpusChoices, SearchPanel } from './SearchPanel.tsx';
import { GeneratePanel, modelChoices } from './GeneratePanel.tsx';
import { AnswerPanel } from './AnswerPanel.tsx';
import { DecidePanel, decideChoices } from './DecidePanel.tsx';
import { ThreadsPanel } from './ThreadsPanel.tsx';

const TABS = [
  {
    id: 'answer',
    label: 'Answer with sources',
    has: (r: AppResource[], _storeThreads: boolean) => corpusChoices(r).length > 0 && modelChoices(r).length > 0,
  },
  {
    id: 'threads',
    label: 'Threads',
    has: (r: AppResource[], storeThreads: boolean) => storeThreads && modelChoices(r).length > 0,
  },
  { id: 'sql', label: 'SQL', has: (r: AppResource[], _storeThreads: boolean) => sqlChoices(r).length > 0 },
  { id: 'search', label: 'Search', has: (r: AppResource[], _storeThreads: boolean) => corpusChoices(r).length > 0 },
  { id: 'generate', label: 'Generate', has: (r: AppResource[], _storeThreads: boolean) => modelChoices(r).length > 0 },
  { id: 'decide', label: 'Decide', has: (r: AppResource[], _storeThreads: boolean) => decideChoices(r).length > 0 },
] as const;
type TabId = (typeof TABS)[number]['id'];

const TAB_KEY = 'mw-workbench-tab';

function savedTab(): string {
  try {
    return sessionStorage.getItem(TAB_KEY) ?? '';
  } catch {
    return '';
  }
}

/** Read once per page load: whether a 401 means a session ended here (see takeEndedSession). */
let endedSession = false;

export function WorkbenchApp() {
  const [info, reload] = useLoad('app', async (signal) => {
    try {
      const r = await request<AppInfo>('/app', { signal });
      if (r.data.csrf_token) setCsrfToken(r.data.csrf_token);
      if (r.data.principal) rememberSession();
      return r;
    } catch (err) {
      if (err instanceof ApiError && err.kind === 'unauthenticated') endedSession = takeEndedSession();
      throw err;
    }
  });
  const [chosen, setChosen] = useState<string>(savedTab);
  const tabRefs = useRef<Record<string, HTMLButtonElement | null>>({});
  const eraseArea = useRef<HTMLDivElement>(null);
  const eraseResult = useRef<HTMLParagraphElement>(null);
  const [returnEraseFocus, setReturnEraseFocus] = useState(false);
  const [eraseState, eraseThreads] = useAction(
    () => request<{ deleted: number }>('/threads', { method: 'DELETE' }),
    () => {
      setReturnEraseFocus(eraseArea.current?.contains(document.activeElement) ?? false);
      reload();
    },
  );
  const loadedApp = info.status === 'ok' ? info.data : null;
  const appName = loadedApp?.app.display_name;
  const storeThreads = Boolean(loadedApp?.app.store_threads);
  const storedThreadCount = loadedApp?.stored_thread_count ?? 0;
  const tabs = loadedApp ? TABS.filter((t) => t.has(loadedApp.resources, storeThreads)) : [];
  const noAccess = tabs.length === 0 && !!loadedApp?.principal && storedThreadCount === 0;
  useEffect(() => {
    if (appName && !noAccess) document.title = `${appName} · Kurokeep`;
  }, [appName, noAccess]);
  useLayoutEffect(() => {
    if (eraseState.status !== 'ok') return;
    if (returnEraseFocus || document.activeElement === document.body) {
      eraseResult.current?.focus({ preventScroll: true });
    }
    if (returnEraseFocus) setReturnEraseFocus(false);
  }, [eraseState.status, noAccess, returnEraseFocus]);

  if (info.status === 'loading') return <Checking product={'Workbench'} />;
  if (info.status === 'error') {
    if (info.error.kind === 'unauthenticated')
      return endedSession ? (
        <Resuming product="Workbench" />
      ) : (
        <SignedOut
          product="Workbench"
          line="Run the SQL operations, corpus searches and model calls an operator has granted you."
        />
      );
    return <LoadFailed product="Workbench" error={info.error} retry={reload} />;
  }

  const app = info.data;
  const { managementOrigin, managementBasePath } = runtime();
  const management = managementOrigin ? `${managementOrigin}${managementBasePath}` : '';
  const eraseStatus = (
    <ActionStatus
      state={eraseState}
      pending="Deleting stored threads"
      success={(r) => (
        <p ref={eraseResult} tabIndex={-1}>
          Deleted {r.deleted} stored {r.deleted === 1 ? 'thread' : 'threads'}.
        </p>
      )}
    />
  );
  const hasThreadsTab = tabs.some((t) => t.id === 'threads');
  const storedThreadsNotice =
    !hasThreadsTab && storedThreadCount > 0 ? (
      <div ref={eraseArea} class="notice notice-row" role="region" aria-label="Stored conversation threads">
        <p>
          You have {storedThreadCount} stored conversation {storedThreadCount === 1 ? 'thread' : 'threads'} in{' '}
          {app.app.display_name}
          {storeThreads
            ? ' (no language model is currently granted to open them).'
            : ' from before thread storage was disabled on this app.'}
        </p>
        <InlineConfirm
          label="Delete my stored threads"
          confirm="Delete all stored threads"
          busy={eraseState.status === 'pending'}
          onConfirm={() => void eraseThreads()}
        >
          Permanently deletes all of your stored threads in {app.app.display_name}.
        </InlineConfirm>
      </div>
    ) : null;
  if (noAccess && app.principal)
    return (
      <NoAccess
        product={app.app.display_name}
        title="Nothing granted yet"
        who={app.principal}
        explain="You can open this app, but no data or models are granted to you through it yet."
        onRecheck={reload}
        notice={eraseState.status === 'ok' ? eraseStatus : undefined}
        {...(management ? { requestLink: `${management}${href('access', 'grant', app.principal.id)}` } : {})}
      />
    );
  const tab: TabId = (tabs.find((t) => t.id === chosen) ?? tabs[0])?.id ?? 'answer';
  const choose = (id: TabId) => {
    setChosen(id);
    try {
      sessionStorage.setItem(TAB_KEY, id);
    } catch {
      // The first tab opens next time instead.
    }
  };
  const onKey = (e: KeyboardEvent, i: number) => {
    const delta = e.key === 'ArrowRight' ? 1 : e.key === 'ArrowLeft' ? -1 : 0;
    let next = delta ? (i + delta + tabs.length) % tabs.length : -1;
    if (e.key === 'Home') next = 0;
    if (e.key === 'End') next = tabs.length - 1;
    const t = tabs[next];
    if (!t) return;
    e.preventDefault();
    choose(t.id);
    tabRefs.current[t.id]?.focus();
  };

  return (
    <>
      <SkipLink />
      <header class="topbar tone-stage">
        <span class="brand">{app.app.display_name}</span>
        {app.release && (
          <span class="release-tag">
            Release <code>{app.release}</code>
          </span>
        )}
        <div class="who">
          {app.principal && (
            <span class="who-name" title={app.principal.display_name || 'Signed in'}>
              {app.principal.display_name || 'Signed in'}
            </span>
          )}
          {management && (
            <a class="button button-quiet button-small" href={management}>
              Operator console
            </a>
          )}
          {app.principal && (
            <button type="button" class="button button-quiet button-small" onClick={() => void signOut()}>
              Sign out
            </button>
          )}
        </div>
      </header>
      <main id="main" class="sheet" tabIndex={-1}>
        <header class="page-head">
          <h1 tabIndex={-1}>Workbench</h1>
          <p class="page-intro">
            Every run is checked against your grants and the app’s allowance. Results show their request ID.
          </p>
        </header>
        {storedThreadsNotice}
        {eraseStatus}
        {tabs.length === 0 && (
          <p class="state">No data or model operations are currently granted to you through this app.</p>
        )}
        {tabs.length > 1 && (
          <div>
            <div class="tabs" role="tablist" aria-label="Workbench tools">
              {tabs.map((t, i) => (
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
                  onClick={() => choose(t.id)}
                  onKeyDown={(e) => onKey(e, i)}
                >
                  {t.label}
                </button>
              ))}
            </div>
          </div>
        )}
        {tabs.map((t) => (
          <section
            key={t.id}
            id={`panel-${t.id}`}
            role={tabs.length > 1 ? 'tabpanel' : undefined}
            aria-labelledby={tabs.length > 1 ? `tab-${t.id}` : undefined}
            aria-label={tabs.length > 1 ? undefined : t.label}
            hidden={tab !== t.id}
            class="tabpanel"
          >
            {t.id === 'sql' && <SqlPanel resources={app.resources} />}
            {t.id === 'search' && <SearchPanel resources={app.resources} />}
            {t.id === 'generate' && <GeneratePanel resources={app.resources} />}
            {t.id === 'threads' && <ThreadsPanel resources={app.resources} />}
            {t.id === 'decide' && <DecidePanel resources={app.resources} />}
            {t.id === 'answer' && <AnswerPanel resources={app.resources} />}
          </section>
        ))}
      </main>
    </>
  );
}
