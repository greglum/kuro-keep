/**
 * Honest states. Every view renders through these, so loading, empty, denied, validation,
 * unavailable and success read the same everywhere.
 */
import type { ComponentChildren } from 'preact';
import { signInUrl, type ApiError } from '../lib/api.ts';
import type { ActionState, Load } from '../lib/hooks.ts';

export function RequestId({ id }: { id: string | null | undefined }) {
  if (!id) return null;
  return (
    <span class="request-id">
      Request <code>{id}</code>
    </span>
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
  unauthenticated: 'Sign in to continue',
  denied: 'You don’t have access to this',
  validation: 'The server did not accept that',
  conflict: 'Something changed since you loaded this',
  budget: 'The allowance for this period is used up',
  not_found: 'Not found',
  unavailable: 'The service is unavailable',
};

function nextStep(error: ApiError) {
  switch (error.kind) {
    case 'unauthenticated':
      return (
        <a class="button button-primary" href={signInUrl()}>
          Sign in
        </a>
      );
    case 'denied':
      return error.code === 'csrf_failed' ? (
        <p>Your session check failed. Reload the page and try again.</p>
      ) : (
        <p>Access is granted by an operator. Ask one for the grant this needs.</p>
      );
    case 'conflict':
      return <p>Reload to see the current state, then try again.</p>;
    case 'budget':
      return <p>New paid work is refused until the period resets or an operator raises the allowance.</p>;
    case 'unavailable':
      return <p>Try again in a moment. If it keeps failing, check the service health.</p>;
    default:
      return null;
  }
}

export function ErrorNotice({ error }: { error: ApiError }) {
  const tone = error.kind === 'validation' || error.kind === 'conflict' ? 'warn' : 'error';
  return (
    <div class={`notice notice-${tone}`}>
      <p class="notice-title">{titles[error.kind]}</p>
      {error.kind !== 'unauthenticated' && <p>{error.message}</p>}
      {nextStep(error)}
      <p class="notice-meta">
        {error.code && (
          <span>
            Code <code>{error.code}</code>
          </span>
        )}
        {error.status > 0 && <span>HTTP {error.status}</span>}
        <RequestId id={error.requestId} />
      </p>
    </div>
  );
}

/** Render a loaded value, or its loading or error state. */
export function Show<T>({
  load,
  label,
  children,
}: {
  load: Load<T>;
  label?: string;
  children: (data: T, requestId: string) => ComponentChildren;
}) {
  if (load.status === 'loading') return <Loading {...(label ? { label } : {})} />;
  if (load.status === 'error') return <ErrorNotice error={load.error} />;
  return <>{children(load.data, load.requestId)}</>;
}

/** Status line for a mutation, announced politely. */
export function ActionStatus<T>({
  state,
  pending = 'Working',
  success,
}: {
  state: ActionState<T>;
  pending?: string;
  success?: (data: T) => ComponentChildren;
}) {
  return (
    <div aria-live="polite" class="action-status">
      {state.status === 'pending' && <p class="state state-loading">{pending}…</p>}
      {state.status === 'error' && <ErrorNotice error={state.error} />}
      {state.status === 'ok' && success && (
        <div class="notice notice-ok">
          {success(state.data)} <RequestId id={state.requestId} />
        </div>
      )}
    </div>
  );
}
