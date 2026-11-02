/**
 * A decision resource's output contract as the console edits it: the label list, the score and
 * the JSON Schema subset. The checks mirror the server's save rules
 * (crates/resources/src/decide/contract.rs and schema.rs) so most mistakes show before saving;
 * the server still checks every save and its refusal shows as is.
 */
import type { DecideOutput } from '../lib/types.ts';

export const MAX_LABELS = 64;
export const MAX_LABEL_CHARS = 64;
export const DEFAULT_MAX_TOKENS = 512;
export const MAX_MAX_TOKENS = 32768;
export const MAX_SCHEMA_BYTES = 16 * 1024;
export const MAX_DEPTH = 8;
export const MAX_PROPERTIES = 64;
const MAX_ENUM = 64;
const MAX_DESCRIPTION = 500;
const TYPES = ['object', 'array', 'string', 'number', 'integer', 'boolean', 'null'];

/** Characters as the server counts them (Unicode scalar values, not UTF-16 units). */
export const chars = (s: string) => [...s].length;

export type OutputKind = DecideOutput['kind'];

export interface LabelRow {
  /** Stable key while labels are edited, moved or briefly duplicated. */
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
    labels: output?.kind === 'label' ? output.labels.map((l) => labelRow(l)) : [labelRow(), labelRow()],
    schemaText: output?.kind === 'json' ? JSON.stringify(output.schema, null, 2) : SAMPLE_SCHEMA,
  };
}

/** Per-row problems by row id, and one for the list as a whole. Labels are compared trimmed. */
export function labelProblems(rows: LabelRow[]): { byRow: Map<number, string>; list: string } {
  const byRow = new Map<number, string>();
  const seen = new Set<string>();
  for (const r of rows) {
    const t = r.text.trim();
    if (!t) byRow.set(r.id, 'Enter a label or remove this row.');
    else if (chars(t) > MAX_LABEL_CHARS) byRow.set(r.id, `At most ${MAX_LABEL_CHARS} characters.`);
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
  const error = schemaProblem(schema);
  return error ? { error } : { schema, error: '' };
}

const isObject = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);

/** The first rule a schema breaks, or '' when the server's subset accepts it. */
export function schemaProblem(schema: unknown): string {
  if (new TextEncoder().encode(JSON.stringify(schema)).length > MAX_SCHEMA_BYTES)
    return `The schema must be at most ${MAX_SCHEMA_BYTES / 1024} KiB.`;
  return node(schema, 0, 'schema');
}

function typeMatches(ty: string, v: unknown): boolean {
  switch (ty) {
    case 'object':
      return isObject(v);
    case 'array':
      return Array.isArray(v);
    case 'string':
      return typeof v === 'string';
    case 'number':
      return typeof v === 'number';
    case 'integer':
      return Number.isInteger(v);
    case 'boolean':
      return typeof v === 'boolean';
    case 'null':
      return v === null;
    default:
      return false;
  }
}

function allowed(key: string, ty: string): boolean {
  switch (key) {
    case 'type':
    case 'enum':
    case 'description':
      return true;
    case 'properties':
    case 'required':
    case 'additionalProperties':
      return ty === 'object';
    case 'items':
      return ty === 'array';
    case 'maxLength':
      return ty === 'string';
    case 'minimum':
    case 'maximum':
      return ty === 'number' || ty === 'integer';
    default:
      return false;
  }
}

function node(v: unknown, depth: number, at: string): string {
  if (depth > MAX_DEPTH) return `${at}: the schema nests deeper than ${MAX_DEPTH} levels.`;
  if (!isObject(v)) return `${at} must be an object.`;
  const ty = v['type'];
  if (typeof ty !== 'string' || !TYPES.includes(ty)) return `${at}.type must be one of ${TYPES.join(', ')}.`;
  const bad = Object.keys(v).find((k) => !allowed(k, ty));
  if (bad) return `${at}: “${bad}” is not supported for type ${ty}.`;
  const d = v['description'];
  if (d !== undefined && (typeof d !== 'string' || chars(d) > MAX_DESCRIPTION))
    return `${at}.description must be text of at most ${MAX_DESCRIPTION} characters.`;
  const e = v['enum'];
  if (e !== undefined) {
    if (!Array.isArray(e) || e.length < 1 || e.length > MAX_ENUM) return `${at}.enum must list 1 to ${MAX_ENUM} values.`;
    if (e.some((i) => !typeMatches(ty, i))) return `${at}.enum values must be of type ${ty}.`;
  }
  if (ty === 'object') return objectNode(v, depth, at);
  if (ty === 'array') return v['items'] === undefined ? '' : node(v['items'], depth + 1, `${at}.items`);
  if (ty === 'string') {
    const n = v['maxLength'];
    return n === undefined || (Number.isInteger(n) && (n as number) >= 0) ? '' : `${at}.maxLength must be a whole number.`;
  }
  if (ty === 'number' || ty === 'integer') {
    const [lo, hi] = [v['minimum'], v['maximum']];
    if (lo !== undefined && typeof lo !== 'number') return `${at}.minimum must be a number.`;
    if (hi !== undefined && typeof hi !== 'number') return `${at}.maximum must be a number.`;
    if (typeof lo === 'number' && typeof hi === 'number' && lo > hi) return `${at}.minimum is above its maximum.`;
  }
  return '';
}

function objectNode(v: Record<string, unknown>, depth: number, at: string): string {
  // Present but not an object (null included) is refused, as on the server.
  const p = 'properties' in v ? v['properties'] : {};
  if (!isObject(p)) return `${at}.properties must be an object.`;
  const names = Object.keys(p);
  if (names.length > MAX_PROPERTIES) return `${at} declares more than ${MAX_PROPERTIES} properties.`;
  for (const name of names) {
    const problem = node(p[name], depth + 1, `${at}.properties.${name}`);
    if (problem) return problem;
  }
  const r = v['required'];
  if (r !== undefined) {
    if (!Array.isArray(r)) return `${at}.required must be a list of property names.`;
    const seen = new Set<string>();
    for (const n of r) {
      if (typeof n !== 'string' || !names.includes(n) || seen.has(n))
        return `${at}.required must name each declared property at most once.`;
      seen.add(n);
    }
  }
  const extra = v['additionalProperties'];
  return extra === undefined || extra === false ? '' : `${at}.additionalProperties may only be false.`;
}

/** The output contract to save, or the first problem with it. Labels are saved trimmed. */
export function buildOutput(d: DecideDraft): { output: DecideOutput; error: '' } | { output?: undefined; error: string } {
  if (d.kind === 'score') return { output: { kind: 'score' }, error: '' };
  if (d.kind === 'label') {
    const { byRow, list } = labelProblems(d.labels);
    if (list || byRow.size > 0) return { error: list || 'Fix the labels marked below.' };
    return { output: { kind: 'label', labels: d.labels.map((r) => r.text.trim()) }, error: '' };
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
