/** SQL results as text, for result tables and for the facts given to a model. */
import type { SqlResult } from './types.ts';

const INEXACT = '[integer too large to show exactly]';
/** A plain column past this is outside every SQL integer type, so it holds floating point. */
const MAX_SQL_INT = 2 ** 64;

/** Parsing rounds integers past the safe range, so two different IDs can read the same. */
const inexact = (v: unknown) => Number.isInteger(v) && !Number.isSafeInteger(v);

export function formatCell(cell: unknown): string {
  if (cell == null) return '';
  // Numbers inside JSON have no integer limit, so there every inexact one is marked.
  if (typeof cell === 'object') return JSON.stringify(cell, (_, v: unknown) => (inexact(v) ? INEXACT : v));
  return inexact(cell) && Math.abs(Number(cell)) <= MAX_SQL_INT ? INEXACT : String(cell);
}

/** Why a result table has no rows. */
export const emptyText = (truncated: boolean) =>
  truncated
    ? 'The operation found rows, but the first was over the operation’s size limit, so none are shown.'
    : 'The operation ran and returned no rows.';

const FACT_ROWS = 50;

/** The result as facts for a model, marked when they are only part of what the query found. */
export function factsText(opName: string, sql: Pick<SqlResult, 'columns' | 'rows' | 'truncated'>): string {
  const rows = sql.rows.slice(0, FACT_ROWS).map((r) => r.map(formatCell).join('\t'));
  const partial = sql.truncated || sql.rows.length > FACT_ROWS;
  const note = partial
    ? ` (partial: only ${rows.length} of the rows found are shown, so do not infer totals or that something is absent)`
    : '';
  return `Facts from ${opName}${note}:\n${[sql.columns.join('\t'), ...rows].join('\n')}`;
}
