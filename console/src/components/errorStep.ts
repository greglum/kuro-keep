/**
 * What an error notice offers next (State.tsx renders it). Kept apart from the component so the
 * mapping runs under `npm test`: a CSRF refusal that has already been retried must send the
 * person to sign in again, not to an operator for a grant.
 */
import type { ApiError } from '../lib/api.ts';
import { ACTION_BUSY_CODE } from '../lib/loadState.ts';

const TITLES: Record<ApiError['kind'], string> = {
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
const CODE_TITLES = new Map<string, string>([
  ['upstream_failed', 'A connected service failed'],
  [ACTION_BUSY_CODE, 'Still working on the previous request'],
]);

/** User-facing alert or warning title, kept here so notice title rules run under `npm test`. */
export function errorTitle(error: Pick<ApiError, 'kind' | 'code' | 'field' | 'message'>): string {
  if (isFieldConflict(error)) return error.message;
  return CODE_TITLES.get(error.code) ?? TITLES[error.kind];
}

type ErrorStep = 'sign-in' | 'fresh-session' | 'ask-for-grant' | 'reload' | 'wait-for-allowance' | 'retry' | null;

/** A conflict that names a field is a refused create (the ID is taken), not stale data: its own
 * message is the title and a reload would not help. */
export const isFieldConflict = (error: Pick<ApiError, 'kind' | 'field'>) => error.kind === 'conflict' && error.field !== '';

export function errorStep(error: Pick<ApiError, 'kind' | 'code' | 'field'>): ErrorStep {
  if (isFieldConflict(error)) return null;
  switch (error.kind) {
    case 'unauthenticated':
      return 'sign-in';
    case 'denied':
      return error.code === 'csrf_failed' ? 'fresh-session' : 'ask-for-grant';
    case 'conflict':
      return 'reload';
    case 'budget':
      return 'wait-for-allowance';
    case 'unavailable':
      return 'retry';
    default:
      return null;
  }
}

/** How a notice offers its step: a sign-in link under the sentence, a button that reloads or
 *  retries the view (only when the view can), or the sentence alone. */
type StepAction =
  { kind: 'sign-in'; text: string } | { kind: 'button'; label: 'Reload' | 'Try again' } | { kind: 'text'; text: string };

export function stepAction(step: ErrorStep, canRetry: boolean): StepAction | null {
  if (step === null) return null;
  if (step === 'sign-in' || step === 'fresh-session') return { kind: 'sign-in', text: STEP_TEXT[step] };
  if ((step === 'reload' || step === 'retry') && canRetry)
    return { kind: 'button', label: step === 'reload' ? 'Reload' : 'Try again' };
  return { kind: 'text', text: STEP_TEXT[step] };
}

/** Whether the server's message shows under the title. Not when it is the title (a field
 *  conflict) or when the step says it better: a sign-in, or a repeated CSRF refusal, whose raw
 *  message would read as a missing grant. */
export const showsMessage = (error: Pick<ApiError, 'kind' | 'code' | 'field'>) =>
  !isFieldConflict(error) && error.kind !== 'unauthenticated' && !(error.kind === 'denied' && error.code === 'csrf_failed');

/** Validation and conflict read as warnings; everything else is an error announced as an alert. */
export const isAlert = (error: Pick<ApiError, 'kind'>) => error.kind !== 'validation' && error.kind !== 'conflict';

/** Whether a view's reload moves focus: only a load that succeeded after "Try again". A first
 *  load or a background reload must not pull focus from someone mid-task, and a failed retry
 *  leaves focus where it is, since its alert announces itself. */
export const focusAfterRetry = (status: 'loading' | 'error' | 'ok', retried: boolean) => retried && status === 'ok';

/** The sentence each step leads with; State.tsx adds the link or button. A repeated CSRF refusal
 *  must read as a session problem, never as a missing grant. */
export const STEP_TEXT: Record<NonNullable<ErrorStep>, string> = {
  'sign-in': 'Sign in again to come back to this page.',
  'fresh-session': 'The session check failed twice, so the change was not made. Signing in again starts a fresh session.',
  'ask-for-grant': 'Access is granted by an operator. Ask one for the grant this needs.',
  reload: 'Reload to see the current state, then try again.',
  'wait-for-allowance': 'New paid work is refused until the period resets or an operator raises the allowance.',
  retry: 'Try again in a moment.',
};
