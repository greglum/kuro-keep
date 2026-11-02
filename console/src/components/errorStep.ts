/**
 * What an error notice offers next (State.tsx renders it). Kept apart from the component so the
 * mapping runs under `npm test`: a CSRF refusal that has already been retried must send the
 * person to sign in again, not to an operator for a grant.
 */
import type { ApiError } from '../lib/api.ts';

export type ErrorStep = 'sign-in' | 'fresh-session' | 'ask-for-grant' | 'reload' | 'wait-for-allowance' | 'retry' | null;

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
