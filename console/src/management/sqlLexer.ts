/**
 * The statement lexer from `crates/resources/src/sql/lexer.rs`, mirrored so placeholder counts,
 * comments and the start rule match the server while typing (docs/SQL-STATEMENTS.md).
 * The server stays the authority. sqlConfig.ts repeats only its write words; the other denied
 * words and the statement-shape rules are not repeated.
 */
import type { Engine } from './sqlConfig.ts';

export type Token =
  { kind: 'word' | 'quoted' | 'string' | 'number' | 'variable' | 'punct'; text: string } | { kind: 'placeholder'; n: number };

export const COMMENTS = 'Comments (--, /* */, and # on MySQL) are not allowed; use the description.';
const UNCLOSED = 'A quote or bracket is not closed.';
const DOLLAR = "Dollar quoting ($$ or $tag$) is not allowed; use '…' strings.";
const UNICODE = 'U& escapes are not allowed; write the characters themselves.';
const DIGIT_NAME = 'A number is followed directly by a name or a quote; add a space, or quote a name that starts with a digit.';
const CHARACTER =
  'Only ASCII is allowed outside quotes, and no control characters but tab and line breaks; quote a name with other letters.';

const isDigit = (c: string | undefined) => c !== undefined && c >= '0' && c <= '9';
const isHex = (c: string | undefined) => c !== undefined && /^[0-9a-fA-F]$/.test(c);
/** The only characters that separate tokens; every other control or non-ASCII character outside quotes is refused. */
const isSpace = (c: string) => c === ' ' || c === '\t' || c === '\n' || c === '\r';
const allowedOutside = (c: string) => c >= ' ' && c <= '~';
const nameChar = (c: string | undefined) => c !== undefined && /^[A-Za-z0-9_$]$/.test(c);
const wordStart = (c: string | undefined, e: Engine) =>
  c !== undefined && (/^[A-Za-z_]$/.test(c) || (e === 'sqlserver' && c === '#'));
const quoteStart = (c: string | undefined, e: Engine) =>
  c === "'" || c === '"' || (c === '`' && e === 'mysql') || (c === '[' && e === 'sqlserver');
const wordChar = (c: string | undefined, e: Engine) => nameChar(c) || (e === 'sqlserver' && (c === '@' || c === '#'));
const opChar = (c: string | undefined, e: Engine) =>
  c !== undefined && ('+-*/<>=~!%^&|:'.includes(c) || (e === 'postgres' && '@#?`'.includes(c)));
const commentAt = (s: string[], i: number, e: Engine) =>
  (s[i] === '-' && s[i + 1] === '-') || (s[i] === '/' && s[i + 1] === '*') || (s[i] === '#' && e === 'mysql');

/** From the opening quote at `i`: the index after the closing `end` and the text inside. */
function quoted(s: string[], i: number, end: string, backslash: boolean): [number, string] | null {
  let text = '';
  for (let j = i + 1; j < s.length;) {
    const c = s[j] ?? '';
    if (backslash && c === '\\') j += 2;
    else if (c === end) {
      if (s[j + 1] !== end) return [j + 1, text];
      text += end;
      j += 2;
    } else {
      text += c;
      j++;
    }
  }
  return null;
}

function digits(s: string[], i: number): number {
  while (isDigit(s[i])) i++;
  return i;
}

/** The index after the number starting at `i` (a digit). */
function number(s: string[], i: number): number {
  if (s[i] === '0' && (s[i + 1] === 'x' || s[i + 1] === 'X')) {
    let j = i + 2;
    while (isHex(s[j])) j++;
    return j;
  }
  let j = digits(s, i);
  if (s[j] === '.') j = digits(s, j + 1);
  if (s[j] === 'e' || s[j] === 'E') {
    const sign = s[j + 1] === '+' || s[j + 1] === '-' ? 1 : 0;
    j = digits(s, j + 1 + sign);
  }
  return j;
}

/** The statement's tokens, or why the server refuses it before any rule runs. */
export function lex(engine: Engine, sql: string): { tokens: Token[] } | { problem: string } {
  const s = [...sql];
  const tokens: Token[] = [];
  const unclosed = { problem: UNCLOSED };
  for (let i = 0; i < s.length;) {
    const c = s[i] ?? '';
    const next = s[i + 1];
    if (isSpace(c)) {
      i++;
      continue;
    }
    if (!allowedOutside(c)) return { problem: CHARACTER };
    if (commentAt(s, i, engine)) return { problem: COMMENTS };
    const quote = (end: string, backslash: boolean, kind: 'string' | 'quoted') => {
      const q = quoted(s, i, end, backslash);
      if (!q) return false;
      tokens.push({ kind, text: q[1] });
      i = q[0];
      return true;
    };
    if (c === "'") {
      if (!quote("'", engine === 'mysql', 'string')) return unclosed;
    } else if (c === '"') {
      if (!quote('"', engine === 'mysql', engine === 'mysql' ? 'string' : 'quoted')) return unclosed;
    } else if ((c === '`' && engine === 'mysql') || (c === '[' && engine === 'sqlserver')) {
      if (!quote(c === '`' ? '`' : ']', false, 'quoted')) return unclosed;
    } else if (c === '?' && engine === 'mysql') {
      tokens.push({ kind: 'placeholder', n: 0 });
      i++;
    } else if (c === '@' && engine !== 'postgres') {
      let j = i + 1 + (next === '@' ? 1 : 0);
      while (wordChar(s[j], engine)) j++;
      const text = s.slice(i, j).join('');
      const p = /^@P(\d+)$/.exec(text);
      tokens.push(p && engine === 'sqlserver' ? { kind: 'placeholder', n: Number(p[1]) } : { kind: 'variable', text });
      i = j;
    } else if (c === '$' && engine === 'postgres' && isDigit(next)) {
      const j = digits(s, i + 1);
      tokens.push({ kind: 'placeholder', n: Number(s.slice(i + 1, j).join('')) });
      i = j;
    } else if (c === '$' && engine === 'postgres' && (next === '$' || wordStart(next, engine))) {
      return { problem: DOLLAR };
    } else if (isDigit(c)) {
      const j = number(s, i);
      if (wordChar(s[j], engine) || quoteStart(s[j], engine)) return { problem: DIGIT_NAME };
      tokens.push({ kind: 'number', text: s.slice(i, j).join('') });
      i = j;
    } else if (wordStart(c, engine)) {
      let j = i + 1;
      while (wordChar(s[j], engine)) j++;
      const w = s.slice(i, j).join('').toUpperCase();
      i = j;
      if (engine === 'postgres' && w === 'E' && s[j] === "'") {
        if (!quote("'", true, 'string')) return unclosed;
      } else if (engine === 'postgres' && w === 'U' && s[j] === '&' && (s[j + 1] === "'" || s[j + 1] === '"')) {
        return { problem: UNICODE };
      } else tokens.push({ kind: 'word', text: w });
    } else if (opChar(c, engine)) {
      let j = i;
      for (; opChar(s[j], engine); j++) if (commentAt(s, j, engine)) return { problem: COMMENTS };
      tokens.push({ kind: 'punct', text: s.slice(i, j).join('') });
      i = j;
    } else {
      tokens.push({ kind: 'punct', text: c });
      i++;
    }
  }
  return { tokens };
}
