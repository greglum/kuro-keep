/**
 * Hash routing. The document path never changes, so the same build works at `/` and at any
 * subpath, and a deep link such as `/platform/#/operations/audit` survives reloads and sign-in.
 */
import { useEffect, useState } from 'preact/hooks';

export function currentRoute(): string[] {
  const raw = location.hash.replace(/^#\/?/, '');
  return raw
    .split('/')
    .filter(Boolean)
    .map((s) => {
      try {
        return decodeURIComponent(s);
      } catch {
        return s;
      }
    });
}

export function href(...parts: string[]): string {
  return `#/${parts.map(encodeURIComponent).join('/')}`;
}

export function navigate(...parts: string[]): void {
  location.hash = href(...parts);
}

export function useRoute(): string[] {
  const [route, setRoute] = useState(currentRoute);
  useEffect(() => {
    const on = () => setRoute(currentRoute());
    window.addEventListener('hashchange', on);
    return () => window.removeEventListener('hashchange', on);
  }, []);
  return route;
}
