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
export const usdToMicros = (dollars: number) => Math.round(dollars * 1_000_000);

/** Every micro of an amount, for a review before money is recorded: at least cents, never rounded. */
export function exactDollars(value: number): string {
  const amount = Math.abs(value);
  const fraction = amount % 1_000_000;
  const whole = (amount - fraction) / 1_000_000;
  return `${value < 0 ? '-' : ''}$${whole}.${String(fraction).padStart(6, '0').replace(/0{1,4}$/, '')}`;
}

export function budgetBody(f: FormData): Pick<Budget, 'token_limit' | 'cost_limit_micros' | 'max_concurrent'> {
  const cost = text(f, 'cost');
  return {
    token_limit: Number(f.get('token_limit')),
    cost_limit_micros: cost === '' ? null : usdToMicros(Number(cost)),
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
    if (cost !== '') body.cost_micros = usdToMicros(Number(cost));
  }
  return body;
}
