import { test } from 'node:test';
import assert from 'node:assert/strict';
import { COMMENTS, lex } from '../src/management/sqlLexer.ts';

const tokens = (engine: 'postgres' | 'mysql' | 'sqlserver', sql: string) => {
  const r = lex(engine, sql);
  if ('problem' in r) throw new Error(r.problem);
  return r.tokens;
};
const problem = (engine: 'postgres' | 'mysql' | 'sqlserver', sql: string) => {
  const r = lex(engine, sql);
  return 'problem' in r ? r.problem : '';
};

test('placeholders follow each engine', () => {
  assert.deepEqual(tokens('postgres', '$12'), [{ kind: 'placeholder', n: 12 }]);
  assert.deepEqual(tokens('mysql', '?'), [{ kind: 'placeholder', n: 0 }]);
  assert.deepEqual(tokens('sqlserver', '@P2 @x'), [
    { kind: 'placeholder', n: 2 },
    { kind: 'variable', text: '@x' },
  ]);
  assert.deepEqual(tokens('mysql', '@P1'), [{ kind: 'variable', text: '@P1' }]);
  assert.deepEqual(tokens('postgres', 'a ? b'), [
    { kind: 'word', text: 'A' },
    { kind: 'punct', text: '?' },
    { kind: 'word', text: 'B' },
  ]);
});

test('quotes and strings follow each engine', () => {
  assert.deepEqual(tokens('postgres', `'it''s' "Col"`), [
    { kind: 'string', text: "it's" },
    { kind: 'quoted', text: 'Col' },
  ]);
  assert.deepEqual(tokens('mysql', `"x" \`t\``), [
    { kind: 'string', text: 'x' },
    { kind: 'quoted', text: 't' },
  ]);
  assert.deepEqual(tokens('sqlserver', '[my col]'), [{ kind: 'quoted', text: 'my col' }]);
  // A backslash escape never closes the string (its text is not kept; only the token count matters).
  assert.deepEqual(
    tokens('postgres', "E'a\\'b' x").map((t) => t.kind),
    ['string', 'word'],
  );
  assert.deepEqual(
    tokens('postgres', "'a\\' x").map((t) => t.kind),
    ['string', 'word'],
  );
  assert.deepEqual(
    tokens('mysql', "'a\\' ?'").map((t) => t.kind),
    ['string'],
  );
  assert.deepEqual(tokens('postgres', '1.5e-3 0x1F'), [
    { kind: 'number', text: '1.5e-3' },
    { kind: 'number', text: '0x1F' },
  ]);
});

test('lex refuses what the server refuses before any rule runs', () => {
  assert.equal(problem('postgres', 'SELECT 1 -- note'), COMMENTS);
  assert.equal(problem('postgres', 'SELECT /* x */ 1'), COMMENTS);
  assert.equal(problem('postgres', 'SELECT 1 +--1'), COMMENTS);
  assert.equal(problem('mysql', 'SELECT 1 # note'), COMMENTS);
  assert.equal(problem('postgres', 'a #> b'), '');
  assert.match(problem('postgres', "SELECT 'open"), /not closed/);
  assert.match(problem('sqlserver', 'SELECT [open'), /not closed/);
  assert.match(problem('postgres', 'SELECT $$x$$'), /Dollar quoting/);
  assert.match(problem('postgres', 'SELECT $tag$x$tag$'), /Dollar quoting/);
  assert.match(problem('postgres', `SELECT U&'d'`), /U& escapes/);
  assert.match(problem('postgres', 'SELECT 1abc'), /number is followed directly by a name/);
  assert.match(problem('mysql', "SELECT 1'x'"), /number is followed directly/);
  assert.match(problem('postgres', 'SELECT café'), /Only ASCII/);
  assert.match(problem('postgres', 'SELECT\u00011'), /Only ASCII/);
  assert.equal(problem('postgres', "SELECT 'café'\t\r\n"), '');
});
