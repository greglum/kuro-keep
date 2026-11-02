/**
 * A decision resource's output contract as the console edits it: the label list, the score and
 * the JSON Schema subset. The label rules mirror the server's (crates/resources/src/decide/contract.rs);
 * the server checks every save, the schema included, and its refusal shows as is.
 */
import type { DecideOutput } from '../lib/types.ts';

export const MAX_LABELS = 64;
export const MAX_LABEL_CHARS = 64;
export const DEFAULT_MAX_TOKENS = 512;
export const MAX_MAX_TOKENS = 32768;
export const MAX_SCHEMA_BYTES = 16 * 1024;
export const MAX_DEPTH = 8;
export const MAX_PROPERTIES = 64;

/** Characters as the server counts them (Unicode scalar values, not UTF-16 units). */
export const chars = (s: string) => [...s].length;

export type OutputKind = DecideOutput['kind'];

export interface LabelRow {
  /** Key for a label's problem; a line of the labels text. */
  id: number;
  text: string;
}

export interface DecideDraft {
  kind: OutputKind;
  labels: LabelRow[];
  schemaText: string;
}

let nextId = 1;
export const labelRow = (text = ''): LabelRow => ({ id: nextId++, text });

const SAMPLE_SCHEMA = `{
  "type": "object",
  "properties": {
    "category": { "type": "string", "enum": ["billing", "technical", "other"] },
    "urgent": { "type": "boolean" }
  },
  "required": ["category", "urgent"],
  "additionalProperties": false
}`;

/** The editor's starting state, from a stored contract or empty. */
export function draftOf(output: DecideOutput | undefined): DecideDraft {
  return {
    kind: output?.kind ?? 'label',
    labels: output?.kind === 'label' ? output.labels.map((l) => labelRow(l)) : [labelRow()],
    schemaText: output?.kind === 'json' ? JSON.stringify(output.schema, null, 2) : SAMPLE_SCHEMA,
  };
}

/** The labels: non-blank lines, trimmed. */
const filled = (rows: LabelRow[]) => rows.filter((r) => r.text.trim());

/** Per-label problems by row id, and one for the list as a whole. Blank lines are skipped. */
export function labelProblems(rows: LabelRow[]): { byRow: Map<number, string>; list: string } {
  const byRow = new Map<number, string>();
  const seen = new Set<string>();
  rows = filled(rows);
  for (const r of rows) {
    const t = r.text.trim();
    if (chars(t) > MAX_LABEL_CHARS) byRow.set(r.id, `At most ${MAX_LABEL_CHARS} characters.`);
    else if (seen.has(t)) byRow.set(r.id, `“${t}” is already a label.`);
    seen.add(t);
  }
  const list = rows.length === 0 ? 'Add at least one label.' : rows.length > MAX_LABELS ? `At most ${MAX_LABELS} labels.` : '';
  return { byRow, list };
}

/** The parsed schema, or why it cannot be saved. Empty text is reported, not ignored. */
export function parseSchema(text: string): { schema: unknown; error: '' } | { schema?: undefined; error: string } {
  if (!text.trim()) return { error: 'Enter a JSON Schema.' };
  let schema: unknown;
  try {
    schema = JSON.parse(text);
  } catch (e) {
    return { error: `Not valid JSON: ${e instanceof Error ? e.message : String(e)}` };
  }
  return { schema, error: '' };
}

const isObject = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);

/** The output contract to save, or the first problem with it. Labels are saved trimmed. */
export function buildOutput(d: DecideDraft): { output: DecideOutput; error: '' } | { output?: undefined; error: string } {
  if (d.kind === 'score') return { output: { kind: 'score' }, error: '' };
  if (d.kind === 'label') {
    const { byRow, list } = labelProblems(d.labels);
    const first = list || [...byRow.values()][0];
    if (first) return { error: `Labels: ${first}` };
    return { output: { kind: 'label', labels: filled(d.labels).map((r) => r.text.trim()) }, error: '' };
  }
  const parsed = parseSchema(d.schemaText);
  return parsed.error
    ? { error: `JSON Schema: ${parsed.error}` }
    : { output: { kind: 'json', schema: parsed.schema }, error: '' };
}

/** One line for a resource card: the labels, the score range or the schema's shape. */
export function outputSummary(output: DecideOutput): string {
  if (output.kind === 'score') return 'Score from 0 to 1';
  if (output.kind === 'label') {
    const shown = output.labels.slice(0, 8).join(', ');
    const more = output.labels.length - 8;
    return `Label: ${shown}${more > 0 ? ` and ${more} more` : ''}`;
  }
  const s = isObject(output.schema) ? output.schema : {};
  const ty = typeof s['type'] === 'string' ? s['type'] : 'value';
  if (ty === 'object' && isObject(s['properties'])) {
    const n = Object.keys(s['properties']).length;
    const req = Array.isArray(s['required']) ? s['required'].length : 0;
    return `JSON object, ${n} ${n === 1 ? 'property' : 'properties'}, ${req} required`;
  }
  if (ty === 'array' && isObject(s['items']) && typeof s['items']['type'] === 'string')
    return `JSON array of ${s['items']['type']}`;
  return `JSON ${ty}`;
}
