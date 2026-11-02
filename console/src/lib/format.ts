const dateFormat = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
const numberFormat = new Intl.NumberFormat();

/** An RFC 3339 string or Unix seconds, in the reader's locale. */
export function when(value: string | number | null | undefined): string {
  if (value == null || value === '') return '';
  const d = new Date(typeof value === 'number' ? value * 1000 : value);
  return Number.isNaN(d.getTime()) ? String(value) : dateFormat.format(d);
}

/**
 * A person as an operator should read them: the subject that identifies them first, with the issuer
 * when more than one is in use, then the display name, which anyone can set at their identity
 * provider. Putting the subject first means a display name that contains parentheses or another
 * person's subject can never read as the identifier. Two people with the same name never look the same.
 */
export function personLabel(p: { display_name?: string | null; subject: string; issuer: string }, withIssuer: boolean): string {
  const id = withIssuer ? `${p.subject} at ${p.issuer}` : p.subject;
  return p.display_name && p.display_name !== p.subject ? `${id} · ${p.display_name}` : id;
}

/** Whether people sign in through more than one issuer, so labels must name it. */
export function manyIssuers(people: { issuer: string }[]): boolean {
  return new Set(people.map((p) => p.issuer)).size > 1;
}

export function count(value: number | null | undefined): string {
  return value == null ? '' : numberFormat.format(value);
}

/** A count of a list read whole: `truncated` (it stopped at its page cap) means there are more. */
export function countOf(value: number, truncated: boolean): string {
  return truncated ? `${count(value)} or more` : count(value);
}

/** An estimate summed over a list read whole: a truncated list makes the sum a lower bound. */
export function heldCost(micros: number, truncated: boolean): string {
  return `${truncated ? 'at least' : 'about'} ${dollars(micros)}`;
}

/** Money is stored in millionths of a US dollar. A charge under $0.0001 reads as such, never as $0.0000. */
export function dollars(micros: number | null | undefined): string {
  if (micros == null) return '';
  if (micros !== 0 && Math.abs(micros) < 100) return micros < 0 ? '-<$0.0001' : '<$0.0001';
  return `$${(micros / 1_000_000).toFixed(micros !== 0 && Math.abs(micros) < 10_000 ? 4 : 2)}`;
}

export function bytes(value: number | null | undefined): string {
  if (value == null) return '';
  const units = ['B', 'KB', 'MB', 'GB'];
  let v = value;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return `${i === 0 ? v : v.toFixed(1)} ${units[i]}`;
}

export function short(id: string | null | undefined): string {
  if (!id) return '';
  return id.length > 12 ? `${id.slice(0, 8)}…` : id;
}

/**
 * The end of an ID, for telling rows apart. Request IDs are UUID v7, whose start is a timestamp:
 * requests in the same minute share it, so `short` would show them the same. The end is random.
 */
export function tail(id: string | null | undefined): string {
  if (!id) return '';
  return id.length > 12 ? `…${id.slice(-8)}` : id;
}

/** Billing states in words. */
export function billing(state: string | null | undefined): string {
  switch (state) {
    case 'reserved':
      return 'Reserved';
    case 'dispatched':
      return 'Sent to provider';
    case 'settled':
      return 'Charged';
    case 'released_no_charge':
      return 'No charge';
    case 'unresolved':
      return 'Unresolved';
    default:
      return state ?? '';
  }
}

const relative = new Intl.RelativeTimeFormat(undefined, { numeric: 'auto' });

/** "5 minutes ago" for the last week, the full date after that. */
export function ago(value: string | number | null | undefined): string {
  if (value == null || value === '') return '';
  const d = new Date(typeof value === 'number' ? value * 1000 : value);
  const t = d.getTime();
  if (Number.isNaN(t)) return String(value);
  const s = Math.round((t - Date.now()) / 1000);
  const abs = Math.abs(s);
  if (abs < 45) return relative.format(0, 'second');
  if (abs < 3600) return relative.format(Math.round(s / 60), 'minute');
  if (abs < 86400) return relative.format(Math.round(s / 3600), 'hour');
  if (abs < 7 * 86400) return relative.format(Math.round(s / 86400), 'day');
  return dateFormat.format(d);
}

/** A time element with the relative text and the exact time on hover and for assistive tech. */
export function isoOf(value: string | number | null | undefined): string {
  if (value == null || value === '') return '';
  const d = new Date(typeof value === 'number' ? value * 1000 : value);
  return Number.isNaN(d.getTime()) ? '' : d.toISOString();
}
