const dateFormat = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
const numberFormat = new Intl.NumberFormat();

/** An RFC 3339 string or Unix seconds, in the reader's locale. */
export function when(value: string | number | null | undefined): string {
  if (value == null || value === '') return '';
  const d = new Date(typeof value === 'number' ? value * 1000 : value);
  return Number.isNaN(d.getTime()) ? String(value) : dateFormat.format(d);
}

export function count(value: number | null | undefined): string {
  return value == null ? '' : numberFormat.format(value);
}

/** Money is stored in millionths of a US dollar. */
export function dollars(micros: number | null | undefined): string {
  if (micros == null) return '';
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
