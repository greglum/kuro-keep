/**
 * The pages before a working session: signed out, signing in again after a session ended, and
 * signed in without access. Shared by the operator console and the Workbench app.
 */
import type { ComponentChildren } from 'preact';
import { useEffect } from 'preact/hooks';
import { signIn, signOut } from '../lib/api.ts';
import type { ApiError } from '../lib/api.ts';
import { CopyButton } from './Controls.tsx';
import { ErrorNotice, Loading, SignInLink } from './State.tsx';

function useTitle(title: string) {
  useEffect(() => {
    document.title = title;
  }, [title]);
}

/** No heading on purpose: the first heading appears with the real page, which is what browser
 *  checks wait for. */
export function Checking({ product }: { product: string }) {
  return (
    <main class="solo" aria-label={product}>
      <div class="auth">
        <Loading label="Checking your session" />
      </div>
    </main>
  );
}

export function SignedOut({ product, line }: { product: string; line: string }) {
  useTitle(product);
  return (
    <main id="main" class="solo">
      <div class="auth">
        <h1>{product}</h1>
        <p class="auth-lead">{line}</p>
        <SignInLink />
      </div>
    </main>
  );
}

/** A session existed in this browser and has ended: go straight back to sign-in. */
export function Resuming({ product }: { product: string }) {
  useTitle(product);
  useEffect(() => {
    signIn();
  }, []);
  return (
    <main id="main" class="solo">
      <div class="auth">
        <h1>{product}</h1>
        <p class="state state-loading" role="status">
          Your session ended. Taking you to sign in…
        </p>
        <SignInLink label="Sign in now" primary={false} />
      </div>
    </main>
  );
}

export function LoadFailed({ product, error, retry }: { product: string; error: ApiError; retry: () => void }) {
  useTitle(product);
  return (
    <main id="main" class="solo">
      <div class="auth">
        <h1 tabIndex={-1}>{product}</h1>
        <ErrorNotice error={error} retry={retry} />
      </div>
    </main>
  );
}

export interface Identity {
  id: string;
  display_name?: string | null | undefined;
  subject?: string | undefined;
  issuer?: string | undefined;
}

/** Signed in, but nothing is granted. Shows who you are and the ID an operator needs. */
export function NoAccess({
  product,
  title,
  who,
  explain,
  onRecheck,
  requestLink,
  notice,
}: {
  product: string;
  title: string;
  who: Identity;
  explain: string;
  onRecheck: () => void;
  /** A console link that opens the grant form with this person chosen. */
  requestLink?: string;
  notice?: ComponentChildren;
}) {
  useTitle(`${title} · ${product}`);
  const name = who.display_name || who.subject || 'this account';
  return (
    <main id="main" class="solo">
      <div class="auth auth-wide">
        <p class="eyebrow">{product}</p>
        <h1>{title}</h1>
        <p class="auth-lead">
          You’re signed in as <strong>{name}</strong>. {explain}
        </p>
        {notice}
        <dl class="identity">
          <div>
            <dt>Principal ID</dt>
            <dd>
              <code>{who.id}</code>
              <CopyButton text={who.id} label="Copy ID" />
            </dd>
          </div>
          {who.subject && (
            <div>
              <dt>Subject</dt>
              <dd>
                <code>{who.subject}</code>
                {who.issuer && <span class="dim"> at {who.issuer}</span>}
              </dd>
            </div>
          )}
        </dl>
        <p class="small">
          {requestLink
            ? 'Send an operator the link: it opens the grant form with you already chosen. Once they grant access, check again.'
            : 'Send the principal ID to an operator. Once they grant access, check again.'}
        </p>
        {requestLink && (
          <p>
            <CopyButton text={requestLink} label="Copy link for an operator" small={false} />
          </p>
        )}
        <div class="form-actions">
          <button type="button" class="button button-primary" onClick={onRecheck}>
            Check again
          </button>
          <button type="button" class="button" onClick={() => void signOut()}>
            Sign out
          </button>
        </div>
      </div>
    </main>
  );
}
