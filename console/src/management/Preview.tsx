/**
 * Read-only preview of a release on the preview origin. The server issues a one-time URL
 * (60 seconds, single use), so the embedded frame and the new tab each get their own URL.
 * The frame uses `allow-scripts allow-same-origin` on the separate preview origin without forms,
 * popups or top navigation. The server's preview CSP is the real boundary; the sandbox is a second one.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import type { Preview } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { ActionStatus } from '../components/State.tsx';

function safePreviewUrl(url: string): string | null {
  try {
    const u = new URL(url, location.href);
    return u.protocol === 'https:' || u.protocol === 'http:' ? u.href : null;
  } catch {
    return null;
  }
}

const createPreview = (app: string, release: string) =>
  request<Preview>('/admin/previews', { method: 'POST', body: { app, release } });

export function PreviewLauncher({
  appId,
  request: asked,
}: {
  appId: string;
  /** The release a row asked to preview; `n` changes on every ask. Nothing shows until one asks. */
  request: { release: string; n: number } | null;
}) {
  const [blocked, setBlocked] = useState(false);
  const [shown, setShown] = useState<{ url: string; release: string } | null>(null);
  const sectionRef = useRef<HTMLDivElement>(null);
  const [embed, runEmbed] = useAction(async (rel: string) => {
    const r = await createPreview(appId, rel);
    const url = safePreviewUrl(r.data.url);
    if (url) setShown({ url, release: rel });
    return r;
  });
  const [tab, runTab] = useAction(async (rel: string, win: Window | null) => {
    try {
      const r = await createPreview(appId, rel);
      const url = safePreviewUrl(r.data.url);
      if (win && url) win.location.replace(url);
      else win?.close();
      return r;
    } catch (err) {
      win?.close();
      throw err;
    }
  });
  useEffect(() => {
    if (!asked) return;
    setShown(null);
    void runEmbed(asked.release);
    sectionRef.current?.scrollIntoView({
      block: 'start',
      behavior: matchMedia('(prefers-reduced-motion: reduce)').matches ? 'auto' : 'smooth',
    });
  }, [asked, runEmbed]);
  if (!asked) return null;
  const release = asked.release;

  const openTab = () => {
    if (tab.status === 'pending') return;
    // Open the tab inside the click so it is not blocked, then point it at the one-time URL.
    const win = window.open('', '_blank');
    if (!win) {
      setBlocked(true);
      return;
    }
    setBlocked(false);
    win.opener = null;
    void runTab(release, win);
  };

  return (
    <div ref={sectionRef} class="anchor">
      <Section title="Read-only preview" id={`preview-${appId}`}>
        <p class="small">
          Opens on the isolated preview origin, where nothing can sign in, submit forms, call APIs or spend money. Each link works
          once, for 60 seconds.
        </p>
        <div class="form-actions">
          <button type="button" class="button" aria-disabled={tab.status === 'pending' || undefined} onClick={openTab}>
            Open <code>{release}</code> in a new tab
          </button>
        </div>
        {blocked && (
          <p class="field-error" role="alert">
            The browser blocked the new tab. Allow pop-ups for this console, or use the preview below.
          </p>
        )}
        <ActionStatus state={tab} pending="Opening the preview in a new tab" />
        <ActionStatus state={embed} pending="Creating a preview link" />
        {shown && (
          <figure class="preview">
            <figcaption>
              <span class="badge badge-off">Read-only</span> <code>{shown.release}</code>. Links, forms and sign-in inside it are
              off.
            </figcaption>
            <iframe
              key={shown.url}
              src={shown.url}
              title={`Read-only preview of release ${shown.release}`}
              // oxlint-disable-next-line react/iframe-missing-sandbox -- preview runs on a distinct origin
              sandbox="allow-scripts allow-same-origin"
              referrerpolicy="no-referrer"
            />
          </figure>
        )}
      </Section>
    </div>
  );
}
