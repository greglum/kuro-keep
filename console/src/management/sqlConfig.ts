/**
 * The SQL resource config as the operator edits it (docs/SQL.md), and the save-time rules the
 * server applies in `crates/resources/src/sql/statement.rs`, mirrored so a mistake shows while
 * typing. The server stays the authority: its denied words and statement shapes are left to it.
 */
import type { Resource } from '../lib/types.ts';
import { lex } from './sqlLexer.ts';
import { withDatabaseRef } from './resourceConfig.ts';

export type Engine = 'postgres' | 'mysql' | 'sqlserver';
export type ParamType = 'text' | 'int' | 'bool' | 'date';

export interface EngineInfo {
  label: string;
  /** How the n-th parameter is written. */
  placeholder: string;
  rule: string;
  connection: string;
  connectionExample: string;
  schema: string;
}

export const ENGINES: Record<Engine, EngineInfo> = {
  postgres: {
    label: 'PostgreSQL',
    placeholder: '$1, $2, …',
    rule: "Start with SELECT, WITH, TABLE or VALUES, one query. Number parameters $1, $2 in the order declared. A number may repeat; the highest equals the parameter count. Use '…' strings (no $$ quoting). INSERT, UPDATE, DELETE and MERGE are refused anywhere (writable CTEs and FOR UPDATE included); quote a column named like one. Each run is read-only and rolled back, and its advisory locks and settings are reset.",
    connection: 'A secret holding a URL such as postgres://reader:…@host:5432/db.',
    connectionExample: 'file:/run/secrets/facts-reader',
    schema: 'The only schema on the search path.',
  },
  mysql: {
    label: 'MySQL / MariaDB',
    placeholder: '?',
    rule: 'Start with SELECT or WITH. Each ? binds the next parameter in order, so a value used twice is declared twice. A ? inside quotes does not count. DDL, SET, INTO, :=, @variables, GET_LOCK, and INSERT, UPDATE, DELETE and MERGE anywhere (FOR UPDATE and the INSERT() function included) are refused on save, since MySQL commits DDL through a read-only transaction.',
    connection: 'A secret holding a URL such as mysql://reader:…@host:3306/db.',
    connectionExample: 'file:/run/secrets/facts-reader',
    schema: 'The default database (USE).',
  },
  sqlserver: {
    label: 'SQL Server',
    placeholder: '@P1, @P2, …',
    rule: 'Experimental: the server accepts SQL Server only with experimental_sqlserver in its config. Start with SELECT or WITH, one query, and write parameters as @P1, @P2; the highest equals the parameter count. Name objects with their schema (facts.v_metrics). T-SQL reserved keywords outside a SELECT query (writes, EXEC, SET, PRINT, IF, cursors), other @variables, a second statement and four-part names are refused on save; quote a column named like one.',
    connection:
      'A secret holding an ADO.NET string (server=tcp:host,1433;database=facts;user=reader;password=…;encrypt=true) or a jdbc:sqlserver:// string. Named instances need an explicit port.',
    connectionExample: 'file:/run/secrets/facts-reader',
    schema: 'The schema that is browsed. Lowercase names only for now.',
  },
};

export const ENGINE_IDS = Object.keys(ENGINES) as Engine[];

export const engineOf = (r: Resource | undefined): Engine => {
  const e = r?.config?.['engine'];
  return e === 'mysql' || e === 'sqlserver' ? e : 'postgres';
};

/* Drafts keep numbers as the text typed, so a half-typed value never jumps. */

export interface ParamDraft {
  key: string;
  name: string;
  type: ParamType;
  required: boolean;
  max_len: string;
  min: string;
  max: string;
}

/** The line SqlParamsEditor shows instead of the list when an operation has no parameters, or
 *  null when it lists them. */
export const paramsEmptyText = (params: readonly ParamDraft[]): string | null =>
  params.length === 0 ? 'None. Add one for each placeholder.' : null;

export interface OperationDraft {
  key: string;
  name: string;
  description: string;
  sql: string;
  max_rows: string;
  params: ParamDraft[];
}

export interface SqlDraft {
  engine: Engine;
  schema: string;
  max_rows: string;
  max_bytes: string;
  timeout_ms: string;
  operations: OperationDraft[];
}

let seq = 0;
export const newKey = () => `k${++seq}`;

export const emptyParam = (): ParamDraft => ({
  key: newKey(),
  name: '',
  type: 'text',
  required: true,
  max_len: '64',
  min: '',
  max: '',
});

export const emptyOperation = (): OperationDraft => ({
  key: newKey(),
  name: '',
  description: '',
  sql: '',
  max_rows: '',
  params: [],
});

const rec = (v: unknown): Record<string, unknown> =>
  v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : {};
const str = (v: unknown) => (typeof v === 'string' ? v : '');
const num = (v: unknown) => (typeof v === 'number' ? String(v) : '');
const TYPES = new Set<unknown>(['text', 'int', 'bool', 'date']);

/** A draft from a stored (or hand-written) config. Unknown fields are dropped. */
export function draftFromConfig(raw: unknown): SqlDraft {
  const c = rec(raw);
  const e = c['engine'];
  const ops = Array.isArray(c['operations']) ? c['operations'] : [];
  return {
    engine: e === 'mysql' || e === 'sqlserver' ? e : 'postgres',
    schema: str(c['schema']),
    max_rows: num(c['max_rows']),
    max_bytes: num(c['max_bytes']),
    timeout_ms: num(c['timeout_ms']),
    operations: ops.map((o) => {
      const op = rec(o);
      const params = Array.isArray(op['params']) ? op['params'] : [];
      return {
        key: newKey(),
        name: str(op['name']),
        description: str(op['description']),
        sql: str(op['sql']),
        max_rows: num(op['max_rows']),
        params: params.map((p) => {
          const pr = rec(p);
          const t = pr['type'];
          return {
            key: newKey(),
            name: str(pr['name']),
            type: TYPES.has(t) ? (t as ParamType) : 'text',
            required: pr['required'] === true,
            max_len: num(pr['max_len']),
            min: num(pr['min']),
            max: num(pr['max']),
          };
        }),
      };
    }),
  };
}

export function draftOf(r: Resource | undefined): SqlDraft {
  if (!r) return { ...draftFromConfig({}), operations: [emptyOperation()] };
  return draftFromConfig(r.config);
}

/** Set `key` only when the text is a number, so absent optionals stay absent (the server
 * refuses unknown and null-shaped noise alike). */
function putNum(out: Record<string, unknown>, key: string, text: string) {
  const t = text.trim();
  if (t !== '' && Number.isFinite(Number(t))) out[key] = Number(t);
}

/** The config the server takes, without `database_url` (the form adds the reference). */
export function configOf(d: SqlDraft): Record<string, unknown> {
  const out: Record<string, unknown> = { engine: d.engine, schema: d.schema.trim() };
  putNum(out, 'max_rows', d.max_rows);
  putNum(out, 'max_bytes', d.max_bytes);
  putNum(out, 'timeout_ms', d.timeout_ms);
  out['operations'] = d.operations.map((o) => {
    const op: Record<string, unknown> = { name: o.name.trim() };
    if (o.description.trim()) op['description'] = o.description.trim();
    op['sql'] = o.sql;
    op['params'] = o.params.map((p) => {
      const pr: Record<string, unknown> = { name: p.name.trim(), type: p.type, required: p.required };
      if (p.type === 'text') putNum(pr, 'max_len', p.max_len);
      if (p.type === 'int') {
        putNum(pr, 'min', p.min);
        putNum(pr, 'max', p.max);
      }
      return pr;
    });
    putNum(op, 'max_rows', o.max_rows);
    return op;
  });
  return out;
}

/* Placeholder counting and the start rule on the server's tokens (sqlLexer.ts). */

/** Parameters a statement uses: the highest $n or @Pn, or the count of MySQL ? (0 when refused). */
export function placeholdersUsed(engine: Engine, sql: string): number {
  const lexed = lex(engine, sql);
  if ('problem' in lexed) return 0;
  const ns = lexed.tokens.flatMap((t) => (t.kind === 'placeholder' ? [t.n] : []));
  return engine === 'mysql' ? ns.length : Math.max(0, ...ns);
}

/** The server's limit on one statement, in UTF-8 bytes (MAX_STATEMENT_BYTES in
 *  crates/resources/src/sql/statement.rs; a test there compares the two). */
export const MAX_STATEMENT_BYTES = 10000;
const utf8 = new TextEncoder();

/** Data-changing words the server refuses anywhere in a PostgreSQL or MySQL statement. */
const WRITES = new Set(['INSERT', 'UPDATE', 'DELETE', 'MERGE']);

const IDENT = /^[a-z_][a-z0-9_]{0,62}$/;
export const isIdent = (s: string) => IDENT.test(s);

/** Problems with one operation's statement, in the server's order. */
export function statementProblem(engine: Engine, op: OperationDraft): string | null {
  const sql = op.sql;
  if (sql.trim() === '' || utf8.encode(sql).length > MAX_STATEMENT_BYTES || sql.includes(';'))
    return 'Write one statement, without ;, up to 10,000 bytes.';
  const lexed = lex(engine, sql);
  if ('problem' in lexed) return lexed.problem;
  const used = placeholdersUsed(engine, sql);
  if (used !== op.params.length)
    return `Uses ${used} ${ENGINES[engine].placeholder.split(',')[0]} placeholder${used === 1 ? '' : 's'} but declares ${op.params.length} parameter${op.params.length === 1 ? '' : 's'}.`;
  const starts = engine === 'postgres' ? ['SELECT', 'WITH', 'TABLE', 'VALUES'] : ['SELECT', 'WITH'];
  const first = lexed.tokens.find((t) => !(t.kind === 'punct' && t.text === '('));
  if (first?.kind !== 'word' || !starts.includes(first.text))
    return `A ${ENGINES[engine].label} statement must start with ${starts.join(', ')}.`;
  // SQL Server refuses these as reserved keywords on the server.
  const write = engine === 'sqlserver' ? undefined : lexed.tokens.find((t) => t.kind === 'word' && WRITES.has(t.text));
  if (write && 'text' in write)
    return `${write.text} is not allowed in a ${ENGINES[engine].label} operation; quote a column of that name.`;
  return null;
}

/** The first problem the server would refuse the draft for, or null. */
export function draftProblem(d: SqlDraft): string | null {
  if (!isIdent(d.schema.trim())) return 'Schema must be a lowercase identifier (a-z, 0-9, _).';
  if (d.operations.length === 0) return 'Add at least one operation.';
  const names = new Set<string>();
  for (const [i, o] of d.operations.entries()) {
    const name = o.name.trim();
    const label = name || `Operation ${i + 1}`;
    if (!isIdent(name) || names.has(name)) return `${label}: the name must be a lowercase identifier, used once.`;
    names.add(name);
    const s = statementProblem(d.engine, o);
    if (s) return `${label}: ${s}`;
    const pnames = new Set<string>();
    for (const p of o.params) {
      const pn = p.name.trim();
      if (!isIdent(pn) || pnames.has(pn)) return `${label}: parameter names must be lowercase identifiers, each used once.`;
      pnames.add(pn);
      const len = Number(p.max_len);
      if (p.type === 'text' && !(Number.isInteger(len) && len >= 1 && len <= 10_000))
        return `${label}: text parameter ${pn} needs a maximum length from 1 to 10,000.`;
    }
  }
  return null;
}

export type Settings = { config: Record<string, unknown> } | { problem: string };

/** Settings typed in the JSON view, when they are an object. */
export function parseSettings(text: string): Settings {
  try {
    const v: unknown = JSON.parse(text);
    if (v && typeof v === 'object' && !Array.isArray(v)) return { config: v as Record<string, unknown> };
  } catch {
    // Reported below.
  }
  return { problem: 'Settings must be a valid JSON object.' };
}

/** The config to save or try: from the form, or from the JSON view when `json` is set, with the
 * database reference typed or kept. */
export function sqlSettings(d: SqlDraft, json: string | null, dbRef: string, currentRef: string | undefined): Settings {
  let config: Record<string, unknown>;
  if (json === null) {
    const p = draftProblem(d);
    if (p) return { problem: p };
    config = configOf(d);
  } else {
    const p = parseSettings(json);
    if ('problem' in p) return p;
    config = { ...p.config };
  }
  const problem = withDatabaseRef(config, dbRef, currentRef);
  return problem ? { problem } : { config };
}
