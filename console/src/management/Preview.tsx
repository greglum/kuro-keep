/**
 * Read-only preview of a release on the preview origin. The server issues a one-time URL
 * (60 seconds, single use), so the embedded frame and the new tab each get their own URL.
 * The frame is sandboxed with scripts only: no same-origin access, forms, popups or top
 * navigation. The server's preview CSP is the real boundary; the sandbox is a second one.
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
  releases,
  request: asked,
}: {
  appId: string;
  releases: string[];
  /** A release a row asked to preview; `n` changes on every ask. */
  request?: { release: string; n: number } | null;
}) {
  const [release, setRelease] = useState(releases[0] ?? '');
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
    setRelease(asked.release);
    setShown(null);
    void runEmbed(asked.release);
    sectionRef.current?.scrollIntoView({
      block: 'start',
      behavior: matchMedia('(prefers-reduced-motion: reduce)').matches ? 'auto' : 'smooth',
    });
  }, [asked, runEmbed]);
  if (releases.length === 0) return null;
  const selected = releases.includes(release) ? release : (releases[0] ?? '');

  const openTab = () => {
    // Open the tab inside the click so it is not blocked, then point it at the one-time URL.
    const win = window.open('', '_blank');
    if (!win) {
      setBlocked(true);
      return;
    }
    setBlocked(false);
    win.opener = null;
    void runTab(selected, win);
  };

  return (
    <div ref={sectionRef} class="anchor">
      <Section title="Read-only preview" id={`preview-${appId}`}>
        <p class="small">
          Opens on the isolated preview origin, where nothing can sign in, submit forms, call APIs or spend money. Each link works
          once, for 60 seconds.
        </p>
        <form
          class="form form-inline"
          onSubmit={(e) => {
            e.preventDefault();
            setShown(null);
            void runEmbed(selected);
          }}
        >
          <label class="field">
            <span>Release</span>
            <select value={selected} onChange={(e) => setRelease(e.currentTarget.value)}>
              {releases.map((r) => (
                <option key={r} value={r}>
                  {r}
                </option>
              ))}
            </select>
          </label>
          <div class="form-actions">
            <button type="submit" class="button button-primary" disabled={embed.status === 'pending'}>
              Show preview here
            </button>
            <button type="button" class="button" disabled={tab.status === 'pending'} onClick={openTab}>
              Open in a new tab
            </button>
          </div>
        </form>
        {blocked && (
          <p class="field-error" role="alert">
            The browser blocked the new tab. Allow pop-ups for this console, or use Show preview here.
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
              sandbox="allow-scripts"
              referrerpolicy="no-referrer"
            />
          </figure>
        )}
      </Section>
    </div>
  );
}
