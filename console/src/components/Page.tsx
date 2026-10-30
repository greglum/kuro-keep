import type { ComponentChildren } from 'preact';
import { useEffect, useRef } from 'preact/hooks';
import { href } from '../lib/router.ts';

/** One h1 per view. Focus moves to it when the view changes, so keyboard and screen reader
 *  users land on the new content. */
export function Page({ title, intro, children }: { title: string; intro?: ComponentChildren; children: ComponentChildren }) {
  const ref = useRef<HTMLHeadingElement>(null);
  useEffect(() => {
    document.title = `${title} · Middleware`;
    ref.current?.focus({ preventScroll: true });
  }, [title]);
  return (
    <>
      <header class="page-head">
        <h1 ref={ref} tabIndex={-1}>
          {title}
        </h1>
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
  items: { id: string; label: string }[];
}) {
  return (
    <nav class="subnav" aria-label={label}>
      <ul>
        {items.map((item) => (
          <li key={item.id}>
            <a href={href(base, item.id)} aria-current={item.id === current ? 'page' : undefined}>
              {item.label}
            </a>
          </li>
        ))}
      </ul>
    </nav>
  );
}

export function Section({ title, children, id }: { title: string; children: ComponentChildren; id?: string }) {
  return (
    <section class="panel" aria-labelledby={id ?? slug(title)}>
      <h2 id={id ?? slug(title)}>{title}</h2>
      {children}
    </section>
  );
}

function slug(s: string): string {
  return `s-${s.toLowerCase().replace(/[^a-z0-9]+/g, '-')}`;
}
