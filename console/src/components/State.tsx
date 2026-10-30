/**
 * Honest states. Every view renders through these, so loading, empty, denied, validation,
 * unavailable and success read the same everywhere.
 */
import type { ComponentChildren } from 'preact';
import { useEffect, useRef } from 'preact/hooks';
import { saveReturnHash, signInHref, type ApiError } from '../lib/api.ts';
import type { ActionState, Load } from '../lib/hooks.ts';

export function RequestId({ id }: { id: string | null | undefined }) {
  if (!id) return null;
  return (
    <span class="request-id">
      Request <code>{id}</code>
    </span>
  );
}

/** Sign in, then come back to this view. */
export function SignInLink({ label = 'Sign in', primary = true }: { label?: string; primary?: boolean }) {
  return (
    <a class={`button${primary ? ' button-primary' : ''}`} href={signInHref()} onClick={saveReturnHash}>
      {label}
    </a>
  );
}

/**
 * A success line that takes focus when it appears. Used where the control that started the change
 * goes away with it (a form that closes, a row that moves), so focus lands on the result instead
 * of the page body.
 */
export function Announce({ text }: { text: string }) {
  const ref = useRef<HTMLParagraphElement>(null);
  useEffect(() => {
    if (text) ref.current?.focus();
  }, [text]);
  return (
    <div aria-live="polite">
      {text && (
        <p ref={ref} class="notice notice-ok" tabIndex={-1}>
          {text}
        </p>
      )}
    </div>
  );
}

/** Skip link that focuses the main region without touching the hash, which holds the route. */
export function SkipLink() {
  return (
    <a
      class="skip"
      href="#main"
      onClick={(e) => {
        e.preventDefault();
        document.getElementById('main')?.focus();
      }}
    >
      Skip to content
    </a>
  );
}

export function Loading({ label = 'Loading' }: { label?: string }) {
  return (
    <p class="state state-loading" role="status">
      {label}…
    </p>
  );
}

export function Empty({ children }: { children: ComponentChildren }) {
  return <div class="state state-empty">{children}</div>;
}

const titles: Record<ApiError['kind'], string> = {
  unauthenticated: 'Your session ended',
  denied: 'You don’t have access to this',
  validation: 'The server did not accept that',
  conflict: 'Something changed since you loaded this',
  budget: 'The allowance for this period is used up',
  not_found: 'Not found',
  unavailable: 'The service is unavailable',
};

function nextStep(error: ApiError, retry?: () => void) {
  switch (error.kind) {
    case 'unauthenticated':
      return (
        <>
          <p>Sign in again to come back to this page.</p>
          <SignInLink label="Sign in again" />
        </>
      );
    case 'denied':
      return error.code === 'csrf_failed' ? (
        <>
          <p>The session check failed twice, so the change was not made. Signing in again starts a fresh session.</p>
          <SignInLink label="Sign in again" />
        </>
      ) : (
        <p>Access is granted by an operator. Ask one for the grant this needs.</p>
      );
    case 'conflict':
      return retry ? (
        <button type="button" class="button button-small" onClick={retry}>
          Reload
        </button>
      ) : (
        <p>Reload to see the current state, then try again.</p>
      );
    case 'budget':
      return <p>New paid work is refused until the period resets or an operator raises the allowance.</p>;
    case 'unavailable':
      return retry ? (
        <button type="button" class="button button-small" onClick={retry}>
          Try again
        </button>
      ) : (
        <p>Try again in a moment.</p>
      );
    default:
      return null;
  }
}

/** Validation and conflict read as warnings; everything else is an error announced as an alert. */
const isAlert = (error: ApiError) => error.kind !== 'validation' && error.kind !== 'conflict';

export function ErrorNotice({ error, retry }: { error: ApiError; retry?: () => void }) {
  const tone = isAlert(error) ? 'error' : 'warn';
  const showMessage = error.kind !== 'unauthenticated' && !(error.kind === 'denied' && error.code === 'csrf_failed');
  return (
    <div class={`notice notice-${tone}`} role={tone === 'error' ? 'alert' : undefined}>
      <p class="notice-title">{titles[error.kind]}</p>
      {showMessage && <p>{error.message}</p>}
      {nextStep(error, retry)}
      {(error.code || error.status > 0 || error.requestId) && (
        <p class="notice-meta">
          {error.code && (
            <span>
              Code <code>{error.code}</code>
            </span>
          )}
          {error.status > 0 && <span>HTTP {error.status}</span>}
          <RequestId id={error.requestId} />
        </p>
      )}
    </div>
  );
}

/** Render a loaded value, or its loading or error state. */
export function Show<T>({
  load,
  label,
  retry,
  children,
}: {
  load: Load<T>;
  label?: string;
  retry?: () => void;
  children: (data: T, requestId: string) => ComponentChildren;
}) {
  if (load.status === 'loading') return <Loading {...(label ? { label } : {})} />;
  if (load.status === 'error') return <ErrorNotice error={load.error} {...(retry ? { retry } : {})} />;
  return <>{children(load.data, load.requestId)}</>;
}

/**
 * Status line for a mutation or a run. The polite live region holds only short text: the pending
 * line, a warning, and either the short success message or, when `announce` is given, a one-line
 * summary such as "12 rows" while the full result renders outside it. Errors that are alerts
 * announce themselves, so they render outside the region too.
 */
export function ActionStatus<T>({
  state,
  pending = 'Working',
  success,
  announce,
}: {
  state: ActionState<T>;
  pending?: string;
  success?: (data: T) => ComponentChildren;
  announce?: (data: T) => string;
}) {
  const result = state.status === 'ok' && success && (
    <div class="notice notice-ok">
      {success(state.data)} <RequestId id={state.requestId} />
    </div>
  );
  const alert = state.status === 'error' && isAlert(state.error);
  return (
    <div class="action-status">
      <div aria-live="polite">
        {state.status === 'pending' && <p class="state state-loading">{pending}…</p>}
        {state.status === 'error' && !alert && <ErrorNotice error={state.error} />}
        {state.status === 'ok' && announce && <p class="visually-hidden">{announce(state.data)}</p>}
        {!announce && result}
      </div>
      {state.status === 'error' && alert && <ErrorNotice error={state.error} />}
      {announce && result}
    </div>
  );
}
