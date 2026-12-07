/**
 * Amounts for allowances and reconciliation. Dollars typed in a form become micros here. A blank cost means
 * "no limit" for an allowance. On settlement, the server handles a blank cost.
 */
import type { Budget } from '../lib/types.ts';

export type Outcome = 'settled' | 'released_no_charge';

/** What the reconcile route accepts. A release carries no usage; a blank cost is left out. */
export interface ReconcileBody {
  to: Outcome;
  reason: string;
  input_tokens?: number;
  output_tokens?: number;
  cost_micros?: number;
}

const text = (f: FormData, name: string) => String(f.get(name) ?? '').trim();
// Keep converted amounts within the integer range the Console can send exactly as JSON.
export const MAX_COST_DOLLARS = Math.floor(Number.MAX_SAFE_INTEGER / 1_000_000);
const usdToMicros = (dollars: number) => Math.round(dollars * 1_000_000);

// A decimal as a number input submits it: sign, digits, optional fraction and exponent.
const DECIMAL = /^([+-]?)(\d*)(?:\.(\d*))?(?:[eE]([+-]?\d+))?$/;

/**
 * Typed dollars to micros from the decimal digits, so a large amount never lands one micro off through
 * binary floating point. Rounds like `usdToMicros` (half up). Text that is not a plain decimal keeps the
 * `Number` path, so its outcome does not change.
 */
export function typedUsdToMicros(typed: string): number {
  const m = DECIMAL.exec(typed);
  const [, sign = '', whole = '', fraction = '', exponent = '0'] = m ?? [];
  if (!m || whole + fraction === '') return usdToMicros(Number(typed));
  const digits = whole + fraction;
  // Where the micros point falls among the digits.
  const point = whole.length + Number(exponent) + 6;
  const negative = sign === '-';
  if (point < 0) return negative ? -0 : 0;
  if (point > digits.length + 309) return usdToMicros(Number(typed));
  const kept = Number(digits.slice(0, point).padEnd(point, '0'));
  const firstDropped = digits[point] ?? '0';
  const tie = firstDropped === '5' && !/[1-9]/.test(digits.slice(point + 1));
  // Math.round sends a tie toward +infinity: up for a charge, toward zero for a negative amount.
  const up = firstDropped >= '5' && !(negative && tie);
  const micros = kept + (up ? 1 : 0);
  return negative ? -micros : micros;
}

/** Every micro of an amount, for a review before money is recorded: at least cents, never rounded. */
export function exactDollars(value: number, symbol = '$'): string {
  const amount = Math.abs(value);
  const fraction = amount % 1_000_000;
  const whole = (amount - fraction) / 1_000_000;
  return `${value < 0 ? '-' : ''}${symbol}${whole}.${String(fraction).padStart(6, '0').replace(/0{1,4}$/, '')}`;
}

/** Exact microdollars when safely representable in JS numbers, otherwise the view's fallback text. */
export function safeExactDollars(value: number, fallback: string): string {
  return Number.isSafeInteger(value) ? exactDollars(value) : fallback;
}

export function budgetBody(f: FormData): Pick<Budget, 'token_limit' | 'cost_limit_micros' | 'max_concurrent'> {
  const cost = text(f, 'cost');
  return {
    token_limit: Number(f.get('token_limit')),
    cost_limit_micros: cost === '' ? null : typedUsdToMicros(cost),
    max_concurrent: Number(f.get('max_concurrent')),
  };
}

/** A release sends no usage: the reserved amount is returned, not charged. */
export function reconcileBody(outcome: Outcome, f: FormData): ReconcileBody {
  const body: ReconcileBody = { to: outcome, reason: text(f, 'reason') };
  if (outcome === 'settled') {
    body.input_tokens = Number(f.get('input_tokens'));
    body.output_tokens = Number(f.get('output_tokens'));
    const cost = text(f, 'cost');
    if (cost !== '') body.cost_micros = typedUsdToMicros(cost);
  }
  return body;
}
