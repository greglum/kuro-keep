import { test } from 'node:test';
import assert from 'node:assert/strict';
import { parseSse } from '../src/lib/stream.ts';

test('parseSse splits complete events and keeps the partial one', () => {
  const { events, rest } = parseSse(
    'event: start\r\ndata: {"request_id":"r1"}\r\n\r\n: keep-alive\n\ndata: line one\ndata:line two\n\nevent: done\n\nevent: delta\ndata: {"te',
  );
  assert.deepEqual(events, [
    { event: 'start', data: '{"request_id":"r1"}' },
    { event: 'message', data: 'line one\nline two' },
    { event: 'done', data: '' },
  ]);
  assert.equal(rest, 'event: delta\ndata: {"te');
});
