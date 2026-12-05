/**
 * When a model resource needs pricing, as the server decides on save
 * (crates/resources/src/connection/mod.rs, `pricing_exempt`, and crates/egress/src/lib.rs, `private_only`).
 * Only an `openai_compatible` connection that allows private networks, sends no key and reaches
 * only private addresses may serve unpriced models. The console reads an IP literal itself; it
 * cannot resolve a hostname, so for a name the server decides when the revision is saved.
 */
import type { Connection } from '../lib/types.ts';

/** `required`: pricing must be set. `optional`: the connection is exempt. `server`: it depends
 * on what the host name resolves to when the server checks. */
export type PricingRule = 'required' | 'optional' | 'server';

/** The rule for a resource on a connection. */
export function pricingRule(c: Connection): PricingRule {
  if (c.protocol !== 'openai_compatible' || !c.allow_private_network || c.auth.kind !== 'none') return 'required';
  let host = '';
  try {
    host = new URL(c.base_url ?? '').hostname;
  } catch {
    return 'required';
  }
  const v4 = ipv4(host);
  if (v4) return privateV4(v4) ? 'optional' : 'required';
  if (host.startsWith('[')) {
    const v6 = ipv6(host.slice(1, -1));
    return v6 && privateV6(v6) ? 'optional' : 'required';
  }
  return host ? 'server' : 'required';
}

/** The URL parser has already normalized any IPv4 form to dotted decimal. */
function ipv4(host: string): number[] | null {
  const parts = host.split('.');
  if (parts.length !== 4 || !parts.every((p) => /^\d{1,3}$/.test(p))) return null;
  const octets = parts.map(Number);
  return octets.every((o) => o <= 255) ? octets : null;
}

/** Private, loopback or shared (100.64/10): allowed only with the private-network flag. */
function privateV4([a = 0, b = 0]: number[]): boolean {
  return (
    a === 10 || a === 127 || (a === 172 && b >= 16 && b < 32) || (a === 192 && b === 168) || (a === 100 && b >= 64 && b < 128)
  );
}

const groups = (s: string) => (s ? s.split(':') : []);

/** Eight 16-bit segments from a normalized IPv6 literal (hex only, as the URL parser writes it). */
function ipv6(text: string): number[] | null {
  const halves = text.split('::');
  if (halves.length > 2) return null;
  const head = groups(halves[0] ?? '');
  const tail = groups(halves[1] ?? '');
  const fill = halves.length === 2 ? 8 - head.length - tail.length : 0;
  if (fill < 0) return null;
  const segs = [...head, ...Array<string>(fill).fill('0'), ...tail];
  if (segs.length !== 8 || !segs.every((s) => /^[0-9a-f]{1,4}$/.test(s))) return null;
  return segs.map((s) => parseInt(s, 16));
}

/** Loopback and unique-local (fc00::/7, minus the AWS metadata address), and IPv4-mapped or
 * well-known NAT64 addresses checked as the IPv4 address they carry. */
function privateV6(s: number[]): boolean {
  const zeros = (n: number) => s.slice(0, n).every((x) => x === 0);
  const carried = () => [(s[6] ?? 0) >> 8, (s[6] ?? 0) & 255, (s[7] ?? 0) >> 8, (s[7] ?? 0) & 255];
  if (zeros(7) && s[7] === 1) return true;
  if (zeros(5) && s[5] === 0xffff) return privateV4(carried());
  if (s[0] === 0x64 && s[1] === 0xff9b && s.slice(2, 6).every((x) => x === 0)) return privateV4(carried());
  const imds = s.join(':') === [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254].join(':');
  return ((s[0] ?? 0) & 0xfe00) === 0xfc00 && !imds;
}
