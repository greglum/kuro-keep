import { test } from 'node:test';
import assert from 'node:assert/strict';
import { configure } from '../src/lib/api.ts';
import { parseSse, streamGenerate } from '../src/lib/stream.ts';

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

test('streamGenerate joins deltas and reads only a done event as success', async (t) => {
  configure({
    mode: 'app',
    apiBase: '/_mw/api/v1',
    basePath: '/',
    managementOrigin: '',
    managementBasePath: '/',
    workbench: null,
  });
  // The generate route answers with `chunks` as the SSE body, split where each case chooses.
  let chunks: string[] = [];
  t.mock.method(globalThis, 'fetch', async () => {
    const body = new ReadableStream({
      start(c) {
        for (const ch of chunks) c.enqueue(new TextEncoder().encode(ch));
        c.close();
      },
    });
    return new Response(body, { headers: { 'content-type': 'text/event-stream' } });
  });
  const run = (sent: string[]) => {
    chunks = sent;
    return streamGenerate(
      'm',
      { messages: [{ role: 'user', content: 'hi' }], max_tokens: 8 },
      new AbortController().signal,
      () => {},
    );
  };
  const opening = [
    'event: start\ndata: {"request_id":"r1","model":"nova"}\n\nevent: delta\ndata: {"te',
    'xt":"Hel"}\n\n',
    'event: delta\ndata: {"text":"lo"}\n\n',
  ];

  const done = await run([...opening, 'event: usage\ndata: {"state":"settled"}\n\nevent: done\ndata: {}\n\n']);
  assert.deepEqual(
    [done.phase, done.text, done.requestId, done.model, done.usage?.state],
    ['done', 'Hello', 'r1', 'nova', 'settled'],
  );

  // A body that ends without done or error was cut off: never reported as an answer.
  const cut = await run(opening);
  assert.deepEqual([cut.phase, cut.text], ['cut_off', 'Hello']);

  const failed = await run([...opening, 'event: error\ndata: {"code":"provider_failed","message":"Down."}\n\n']);
  assert.deepEqual([failed.phase, failed.error], ['error', { code: 'provider_failed', message: 'Down.' }]);
});
