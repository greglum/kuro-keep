import { test } from 'node:test';
import assert from 'node:assert/strict';
import { activeOf, isRollback, readyRelease } from '../src/management/releaseStatus.ts';

const rel = (release: string, created_at: number, state = 'validated') => ({ upload_id: `u-${release}`, release, state, created_at }) as never;
const list = (active: string | null, ...items: never[]) => ({ items, active_release: active, release_version: 3 });

test('activeOf and isRollback compare against the live release', () => {
  const l = list('2.0', rel('1.0', 10), rel('2.0', 20), rel('3.0', 30));
  assert.equal((activeOf(l) as { release: string } | undefined)?.release, '2.0');
  assert.equal(isRollback(l, rel('1.0', 10)), true);
  assert.equal(isRollback(l, rel('3.0', 30)), false);
  assert.equal(isRollback(list(null, rel('1.0', 10)), rel('1.0', 10)), false);
});

test('uploads in the same second fall back to the server order, newest first', () => {
  const name = (r: unknown) => (r as { release: string } | null)?.release ?? null;
  // A rejected re-upload of the live ID is newer but is not the live upload.
  const l = list('2.0', rel('3.0', 20), rel('2.0', 20, 'rejected'), rel('2.0', 20), rel('1.0', 20));
  assert.equal((activeOf(l) as { state: string } | undefined)?.state, 'validated');
  assert.equal(isRollback(l, rel('1.0', 20)), true);
  assert.equal(isRollback(l, rel('3.0', 20)), false);
  assert.equal(name(readyRelease(l)), '3.0');
});

test('readyRelease is the newest validated release newer than the live one', () => {
  const name = (r: unknown) => (r as { release: string } | null)?.release ?? null;
  assert.equal(name(readyRelease(list(null, rel('1.0', 10), rel('2.0', 20)))), '2.0');
  assert.equal(name(readyRelease(list('2.0', rel('1.0', 10), rel('2.0', 20)))), null);
  assert.equal(name(readyRelease(list('2.0', rel('2.0', 20), rel('3.0', 30), rel('4.0', 40, 'rejected')))), '3.0');
  assert.equal(name(readyRelease(list('2.0', rel('2.0', 20), rel('3.0', 30, 'retired')))), null);
});
