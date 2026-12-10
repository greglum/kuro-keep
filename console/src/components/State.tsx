/**
 * Honest states. Every view renders through these, so loading, empty, denied, validation,
 * unavailable and success read the same everywhere.
 */
import type { ComponentChildren } from 'preact';
import { useEffect, useId, useRef, useState } from 'preact/hooks';
import { fieldName, saveReturnHash, signInHref, type ApiError } from '../lib/api.ts';
import type { ActionState, Load } from '../lib/hooks.ts';
import { ACTION_BUSY_CODE } from '../lib/loadState.ts';
import { errorStep, focusAfterRetry, isAlert, isFieldConflict, showsMessage, stepAction } from './errorStep.ts';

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
export function Announce({ text, children }: { text: string; children?: ComponentChildren }) {
  const ref = useRef<HTMLParagraphElement>(null);
  useEffect(() => {
    if (text) ref.current?.focus();
  }, [text]);
  return (
    <div aria-live="polite">
      {text && (
        <p ref={ref} class="notice notice-ok" tabIndex={-1}>
          {text} {children}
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

/** Codes whose kind title would mislead: a 502 `upstream_failed` means a connected provider or
 *  server failed, not Kurokeep, and `request_in_progress` is a local guard rather than downtime. */
const codeTitles = new Map<string, string>([
  ['upstream_failed', 'A connected service failed'],
  [ACTION_BUSY_CODE, 'Still working on the previous request'],
]);

/**
 * Reloading unmounts the button that asked for it, so focus moves first to the heading of the
 * section being reloaded (the view's h1 outside a section). The next Tab enters the new content,
 * and a second failure's alert announces itself.
 */
function reloadFrom(e: Event, retry: () => void) {
  const button = e.currentTarget as HTMLElement;
  const heading =
    button.closest('section')?.querySelector<HTMLElement>('h2[tabindex]') ?? document.querySelector<HTMLElement>('main h1');
  heading?.focus({ preventScroll: true });
  retry();
}

function nextStep(error: ApiError, retry?: () => void) {
  const action = stepAction(errorStep(error), retry !== undefined);
  if (action === null) return null;
  if (action.kind === 'sign-in')
    return (
      <>
        <p>{action.text}</p>
        <SignInLink label="Sign in again" />
      </>
    );
  if (action.kind === 'button')
    return (
      retry && (
        <button type="button" class="button button-small" onClick={(e) => reloadFrom(e, retry)}>
          {action.label}
        </button>
      )
    );
  return <p>{action.text}</p>;
}

export function ErrorNotice({ error, retry }: { error: ApiError; retry?: () => void }) {
  const tone = isAlert(error) ? 'error' : 'warn';
  const ownTitle = isFieldConflict(error);
  return (
    <div class={`notice notice-${tone}`} role={tone === 'error' ? 'alert' : undefined}>
      <p class="notice-title">{ownTitle ? error.message : (codeTitles.get(error.code) ?? titles[error.kind])}</p>
      {showsMessage(error) && <p>{error.message}</p>}
      {error.fix && <p>{error.fix}</p>}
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

/**
 * Render a loaded value, or its loading or error state. Outside a section, "Try again" can only park
 * focus on the h1 while the content reloads; `retryFocus` names the element (a heading with
 * tabindex -1, or a control) that takes focus once a retried load arrives.
 */
export function Show<T>({
  load,
  label,
  retry,
  retryFocus,
  children,
}: {
  load: Load<T>;
  label?: string;
  retry?: () => void;
  retryFocus?: string;
  children: (data: T, requestId: string) => ComponentChildren;
}) {
  const [retried, setRetried] = useState(false);
  useEffect(() => {
    if (!focusAfterRetry(load.status, retried)) return;
    setRetried(false);
    if (retryFocus) document.getElementById(retryFocus)?.focus();
  }, [load.status, retried, retryFocus]);
  if (load.status === 'loading') return <Loading {...(label ? { label } : {})} />;
  if (load.status === 'error') {
    const again = retry
      ? () => {
          setRetried(true);
          retry();
        }
      : undefined;
    return <ErrorNotice error={load.error} {...(again ? { retry: again } : {})} />;
  }
  return <>{children(load.data, load.requestId)}</>;
}

/** The server's message for the form control `name`, when the action's error points at it. */
function fieldError(state: ActionState<unknown>, name: string): string {
  if (state.status !== 'error' || !state.error.field) return '';
  const pointer = state.error.field;
  const matches = name.startsWith('/') ? pointer === name || pointer.startsWith(`${name}/`) : fieldName(pointer) === name;
  return matches ? state.error.message : '';
}

/** The server's fix for that same refusal, or '' when it gives none. */
function fieldFix(state: ActionState<unknown>, name: string): string {
  return fieldError(state, name) && state.status === 'error' ? state.error.fix : '';
}

/** Attributes that tie a control to its FieldError: `describedBy` is the control's own help. */
export function fieldProps(message: string, id: string, describedBy?: string) {
  const ids = [describedBy, message ? id : ''].filter(Boolean).join(' ');
  return { 'aria-invalid': message ? ('true' as const) : undefined, 'aria-describedby': ids || undefined };
}

/**
 * The server's refusal of one field, under that field. It moves focus to the field's control when
 * it appears, so the control's description reads the message. Pair it with `fieldProps` on the
 * control and name the field in ActionStatus `inline`, so the message is not said twice. The
 * server's `fix` shows under the message as the field's hint, inside the same described element.
 */
export function FieldError({ id, message, fix = '' }: { id: string; message: string; fix?: string }) {
  const ref = useRef<HTMLElement>(null);
  useEffect(() => {
    if (message) ref.current?.closest('.field, .check')?.querySelector<HTMLElement>('input:not(:disabled), select:not(:disabled), textarea:not(:disabled)')?.focus();
  }, [message]);
  if (!message) return null;
  return (
    <small ref={ref} id={id} class="field-error">
      {message}
      {fix && <span class="field-error-fix">{fix}</span>}
    </small>
  );
}

/** Pair controls with inline errors, keeping any IDs supplied by the form. */
export function useFieldFeedback(state: ActionState<unknown>, ids?: Readonly<Record<string, string>>) {
  const prefix = useId();
  const errorId = (field: string) =>
    (ids && Object.hasOwn(ids, field) ? ids[field] : undefined) ?? `${prefix}-${encodeURIComponent(field)}`;
  return {
    props: (field: string, describedBy?: string) => fieldProps(fieldError(state, field), errorId(field), describedBy),
    error: (field: string) => (
      <FieldError id={errorId(field)} message={fieldError(state, field)} fix={fieldFix(state, field)} />
    ),
  };
}

const NO_FIELDS: string[] = [];

/**
 * Status line for a mutation or a run. The polite live region holds only short text: the pending
 * line, a warning, and either the short success message or, when `announce` is given, a one-line
 * summary such as "12 rows" while the full result renders outside it. Errors that are alerts
 * announce themselves, so they render outside the region too. An error on a field named in
 * `inline` shows only at that field (FieldError); any other field falls back to this notice.
 */
export function ActionStatus<T>({
  state,
  pending = 'Working',
  success,
  announce,
  inline = NO_FIELDS,
}: {
  state: ActionState<T>;
  pending?: string;
  success?: (data: T) => ComponentChildren;
  announce?: (data: T) => string;
  inline?: string[];
}) {
  const atField = state.status === 'error' && inline.some((name) => fieldError(state, name) !== '');
  const result = state.status === 'ok' && success && (
    <div class="notice notice-ok">
      {success(state.data)} <RequestId id={state.requestId} />
    </div>
  );
  const alert = state.status === 'error' && !atField && isAlert(state.error);
  return (
    <div class="action-status">
      <div aria-live="polite">
        {state.status === 'pending' && <p class="state state-loading">{pending}…</p>}
        {state.status === 'error' && !alert && !atField && <ErrorNotice error={state.error} />}
        {state.status === 'ok' && announce && <p class="visually-hidden">{announce(state.data)}</p>}
        {!announce && result}
      </div>
      {state.status === 'error' && alert && <ErrorNotice error={state.error} />}
      {announce && result}
    </div>
  );
}
