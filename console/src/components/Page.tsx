import type { ComponentChildren } from 'preact';
import { useEffect, useRef } from 'preact/hooks';
import { href } from '../lib/router.ts';

/** One h1 per view. Focus moves to it when the view changes, so keyboard and screen reader
 *  users land on the new content. */
export function Page({
  title,
  intro,
  back,
  actions,
  children,
}: {
  title: string;
  intro?: ComponentChildren;
  back?: { href: string; label: string };
  actions?: ComponentChildren;
  children: ComponentChildren;
}) {
  const ref = useRef<HTMLHeadingElement>(null);
  useEffect(() => {
    document.title = `${title} · Middleware`;
    ref.current?.focus({ preventScroll: true });
  }, [title]);
  return (
    <>
      <header class="page-head">
        {back && (
          <a class="back" href={back.href}>
            <span aria-hidden="true">←</span> {back.label}
          </a>
        )}
        <div class="page-title">
          <h1 ref={ref} tabIndex={-1}>
            {title}
          </h1>
          {actions && <div class="page-actions">{actions}</div>}
        </div>
        {intro && <div class="page-intro">{intro}</div>}
      </header>
      {children}
    </>
  );
}

/** Section links within a view. Links, not ARIA tabs, because each section has its own URL. */
export function SubNav({
  label,
  base,
  current,
  items,
}: {
  label: string;
  base: string;
  current: string;
  items: { id: string; label: string; count?: number | undefined }[];
}) {
  // On a narrow screen the strip scrolls sideways; bring the current section into view, again when a
  // count arrives and widens a link. Only the strip scrolls (scrollIntoView would also move the page
  // when a late count arrives after the reader has scrolled down).
  const ref = useRef<HTMLElement>(null);
  const counts = items.map((i) => i.count ?? '').join();
  useEffect(() => {
    const strip = ref.current?.querySelector('ul');
    const link = strip?.querySelector<HTMLElement>('a[aria-current="page"]');
    if (!strip || !link) return;
    const left = link.offsetLeft;
    const right = left + link.offsetWidth;
    const target =
      left < strip.scrollLeft ? left : right > strip.scrollLeft + strip.clientWidth ? right - strip.clientWidth : null;
    if (target === null) return;
    strip.scrollTo({
      left: target,
      behavior: matchMedia('(prefers-reduced-motion: reduce)').matches ? 'auto' : 'smooth',
    });
  }, [current, counts]);
  return (
    <nav ref={ref} class="subnav" aria-label={label}>
      <ul>
        {items.map((item) => (
          <li key={item.id}>
            <a href={href(base, item.id)} aria-current={item.id === current ? 'page' : undefined}>
              {item.label}
              {item.count ? <span class="count">{item.count}</span> : null}
            </a>
          </li>
        ))}
      </ul>
    </nav>
  );
}

/** A titled group. `panel` puts it on a card; plain sections sit on the sheet. */
export function Section({
  title,
  children,
  id,
  panel = true,
  aside,
}: {
  title: string;
  children: ComponentChildren;
  id?: string;
  panel?: boolean;
  aside?: ComponentChildren;
}) {
  const hid = id ?? slug(title);
  return (
    <section class={panel ? 'panel' : 'group'} aria-labelledby={hid}>
      <div class="section-head">
        {/* A focus target when this section reloads (State.tsx). */}
        <h2 id={hid} tabIndex={-1}>
          {title}
        </h2>
        {aside && <div class="section-aside">{aside}</div>}
      </div>
      {children}
    </section>
  );
}

function slug(s: string): string {
  return `s-${s.toLowerCase().replace(/[^a-z0-9]+/g, '-')}`;
}
