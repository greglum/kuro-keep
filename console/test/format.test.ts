import { test } from 'node:test';
import assert from 'node:assert/strict';
import { ago, billing, bytes, countOf, dollars, heldCost, isoOf, manyIssuers, personLabel, short, tail, when } from '../src/lib/format.ts';
import { archiveType, uploadError } from '../src/lib/upload.ts';

test('dollars shows four places only for small non-zero amounts', () => {
  assert.equal(dollars(null), '');
  assert.equal(dollars(0), '$0.00');
  assert.equal(dollars(9), '<$0.0001');
  assert.equal(dollars(-9), '-<$0.0001');
  assert.equal(dollars(100), '$0.0001');
  assert.equal(dollars(2_500), '$0.0025');
  assert.equal(dollars(-2_500), '$-0.0025');
  assert.equal(dollars(10_000), '$0.01');
  assert.equal(dollars(12_340_000), '$12.34');
});

test('bytes rolls units up to GB', () => {
  assert.equal(bytes(undefined), '');
  assert.equal(bytes(1023), '1023 B');
  assert.equal(bytes(1536), '1.5 KB');
  assert.equal(bytes(5 * 1024 ** 2), '5.0 MB');
  assert.equal(bytes(2048 * 1024 ** 3), '2048.0 GB');
});

test('personLabel puts the subject first and names the issuer when asked', () => {
  const p = { subject: 'ana', issuer: 'idp', display_name: 'Ana (admin)' };
  assert.equal(personLabel(p, false), 'ana · Ana (admin)');
  assert.equal(personLabel(p, true), 'ana at idp · Ana (admin)');
  assert.equal(personLabel({ ...p, display_name: 'ana' }, false), 'ana');
  assert.equal(personLabel({ ...p, display_name: null }, false), 'ana');
  assert.equal(manyIssuers([{ issuer: 'a' }, { issuer: 'a' }]), false);
  assert.equal(manyIssuers([{ issuer: 'a' }, { issuer: 'b' }]), true);
});

test('short, billing and the time helpers keep unreadable input readable', () => {
  assert.equal(short('abcdefghijkl'), 'abcdefghijkl');
  assert.equal(short('abcdefghijklm'), 'abcdefgh…');
  assert.equal(short(null), '');
  assert.equal(billing('released_no_charge'), 'No charge');
  assert.equal(billing('new_state'), 'new_state');
  assert.equal(billing(undefined), '');
  assert.equal(isoOf(0), '1970-01-01T00:00:00.000Z');
  assert.equal(isoOf('2026-11-01T00:00:00Z'), '2026-11-01T00:00:00.000Z');
  assert.equal(isoOf('garbage'), '');
  assert.equal(when('garbage'), 'garbage');
  assert.equal(ago('garbage'), 'garbage');
  assert.equal(ago(''), '');
});

test('ago buckets by size and falls back to the date after a week', () => {
  const now = Date.now() / 1000;
  const shown = [10, 600, 7200, 3 * 86400].map((s) => ago(now - s));
  assert.equal(new Set(shown).size, 4, shown.join(' | '));
  assert.equal(ago(now - 10), ago(now + 10));
  const old = now - 8 * 86400;
  assert.equal(ago(old), when(old));
});

test('upload sends the archive type and reads a refusal envelope', () => {
  assert.equal(archiveType('site.TGZ'), 'application/gzip');
  assert.equal(archiveType('site.tar.gz'), 'application/gzip');
  assert.equal(archiveType('site.tar'), 'application/x-tar');
  assert.equal(archiveType('site.gz.tar'), 'application/x-tar');
  const env = uploadError(422, JSON.stringify({ error: { code: 'archive_invalid', message: 'Bad.', request_id: 'r1' } }), 'h1');
  assert.deepEqual([env.status, env.code, env.kind, env.message, env.requestId], [422, 'archive_invalid', 'validation', 'Bad.', 'r1']);
  const field = uploadError(409, JSON.stringify({ error: { code: 'conflict', message: 'Taken.', field: '/release', fix: 'Bump it.' } }), 'h3');
  assert.deepEqual([field.field, field.fix], ['/release', 'Bump it.']);
  const bare = uploadError(413, '<html>', 'h2');
  assert.deepEqual([bare.code, bare.message, bare.requestId], ['', 'The server answered 413 without details.', 'h2']);
});

test('countOf says "or more" only when the list stopped at its page cap', () => {
  assert.equal(countOf(200, false), '200');
  assert.equal(countOf(10000, true), '10,000 or more');
});

test('heldCost is a lower bound only when the unresolved list was truncated', () => {
  assert.equal(heldCost(1_500_000, false), 'about $1.50');
  assert.equal(heldCost(1_500_000, true), 'at least $1.50');
});

test('tail tells apart UUID v7 request IDs from the same minute', () => {
  const a = '019a4c2e-7b10-7f3a-9c41-5d2e8a61b0f4';
  const b = '019a4c2e-7c55-7d02-8e19-a3f07c4d92e1';
  assert.equal(short(a), short(b));
  assert.notEqual(tail(a), tail(b));
  assert.equal(tail(a), '…8a61b0f4');
  assert.equal(tail('fx-1'), 'fx-1');
  assert.equal(tail(null), '');
});
