import { test } from 'node:test';
import assert from 'node:assert/strict';
import { configure } from '../src/lib/api.ts';
import { parseSse, streamGenerate, streamThreadTurn } from '../src/lib/stream.ts';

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

test('streamGenerate keeps a complete done result when the connection resets afterward', async (t) => {
  configure({
    mode: 'app',
    apiBase: '/_mw/api/v1',
    basePath: '/',
    managementOrigin: '',
    managementBasePath: '/',
    workbench: null,
  });
  t.mock.method(globalThis, 'fetch', async () => {
    let pulls = 0;
    const body = new ReadableStream({
      async pull(c) {
        pulls += 1;
        if (pulls === 1) {
          c.enqueue(new TextEncoder().encode('event: delta\ndata: {"text":"Hi"}\n\nevent: done\ndata: {}\n\n'));
          return;
        }
        // The next read fails after the client has seen done.
        await new Promise((r) => setTimeout(r, 10));
        c.error(new TypeError('network connection was reset'));
      },
    });
    return new Response(body, { headers: { 'content-type': 'text/event-stream' } });
  });
  const phases: string[] = [];
  const res = await streamGenerate(
    'm',
    { messages: [{ role: 'user', content: 'hi' }], max_tokens: 8 },
    new AbortController().signal,
    (s) => phases.push(s.phase),
  );
  assert.deepEqual([res.phase, res.text], ['done', 'Hi']);
  assert.ok(!phases.includes('cut_off'));
});

test('streamGenerate retries once after refreshing CSRF token on csrf_failed', async (t) => {
  configure({
    mode: 'app',
    apiBase: '/_mw/api/v1',
    basePath: '/',
    managementOrigin: '',
    managementBasePath: '/',
    workbench: null,
  });
  let postCount = 0;
  let secondHeader = '';
  t.mock.method(globalThis, 'fetch', async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    if (url.endsWith('/app')) {
      return new Response(JSON.stringify({ csrf_token: 'fresh-csrf-token' }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    }
    postCount += 1;
    if (postCount === 1) {
      return new Response(JSON.stringify({ error: { code: 'csrf_failed', message: 'CSRF expired' } }), {
        status: 403,
        headers: { 'content-type': 'application/json' },
      });
    }
    const hdrs = init?.headers as Record<string, string> | undefined;
    secondHeader = hdrs?.['x-csrf-token'] ?? '';
    return new Response('event: start\ndata: {"request_id":"r2"}\n\nevent: done\ndata: {}\n\n', {
      status: 200,
      headers: { 'content-type': 'text/event-stream' },
    });
  });
  const res = await streamGenerate(
    'm',
    { messages: [{ role: 'user', content: 'hi' }], max_tokens: 8 },
    new AbortController().signal,
    () => {},
  );
  assert.equal(postCount, 2);
  assert.equal(secondHeader, 'fresh-csrf-token');
  assert.equal(res.phase, 'done');
});

test('streamGenerate aborts promptly when Stop fires during CSRF refresh', async (t) => {
  configure({
    mode: 'app',
    apiBase: '/_mw/api/v1',
    basePath: '/',
    managementOrigin: '',
    managementBasePath: '/',
    workbench: null,
  });
  let postCount = 0;
  let abortedRefresh = false;
  const ctrl = new AbortController();
  t.mock.method(globalThis, 'fetch', async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    if (url.endsWith('/app')) {
      return new Promise<Response>((_resolve, reject) => {
        const sig = init?.signal;
        if (sig?.aborted) {
          abortedRefresh = true;
          reject(new DOMException('Aborted', 'AbortError'));
          return;
        }
        sig?.addEventListener(
          'abort',
          () => {
            abortedRefresh = true;
            reject(new DOMException('Aborted', 'AbortError'));
          },
          { once: true },
        );
      });
    }
    postCount += 1;
    return new Response(JSON.stringify({ error: { code: 'csrf_failed', message: 'CSRF expired' } }), {
      status: 403,
      headers: { 'content-type': 'application/json' },
    });
  });
  const pending = streamGenerate(
    'm',
    { messages: [{ role: 'user', content: 'hi' }], max_tokens: 8 },
    ctrl.signal,
    () => {},
  );
  setTimeout(() => ctrl.abort(), 5);
  const res = await pending;
  assert.equal(postCount, 1);
  assert.equal(abortedRefresh, true);
  assert.equal(res.phase, 'cancelled');
});

test('streamGenerate reports cancelled when Stop fires while reading a 403 error body', async (t) => {
  configure({
    mode: 'app',
    apiBase: '/_mw/api/v1',
    basePath: '/',
    managementOrigin: '',
    managementBasePath: '/',
    workbench: null,
  });

  const abortable403 = (sig?: AbortSignal | null) =>
    new Response(
      new ReadableStream<Uint8Array>({
        start(controller) {
          const reject = () => controller.error(new DOMException('Aborted', 'AbortError'));
          if (sig?.aborted) {
            reject();
            return;
          }
          sig?.addEventListener('abort', reject, { once: true });
        },
      }),
      { status: 403, headers: { 'content-type': 'application/json' } },
    );

  // 1. Abort while decoding the initial 403 response body.
  {
    const ctrl = new AbortController();
    t.mock.method(globalThis, 'fetch', async (_input: string | URL | Request, init?: RequestInit) => {
      setTimeout(() => ctrl.abort(), 5);
      return abortable403(init?.signal);
    });
    const res = await streamGenerate(
      'm',
      { messages: [{ role: 'user', content: 'hi' }], max_tokens: 8 },
      ctrl.signal,
      () => {},
    );
    assert.equal(res.phase, 'cancelled');
  }

  // 2. Abort while decoding the retry 403 response body after CSRF refresh.
  {
    let postCount = 0;
    const ctrl = new AbortController();
    t.mock.method(globalThis, 'fetch', async (input: string | URL | Request, init?: RequestInit) => {
      const url = String(input);
      if (url.endsWith('/app')) {
        return new Response(JSON.stringify({ csrf_token: 'fresh' }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      postCount += 1;
      if (postCount === 1) {
        return new Response(JSON.stringify({ error: { code: 'csrf_failed', message: 'CSRF expired' } }), {
          status: 403,
          headers: { 'content-type': 'application/json' },
        });
      }
      setTimeout(() => ctrl.abort(), 5);
      return abortable403(init?.signal);
    });
    const res = await streamGenerate(
      'm',
      { messages: [{ role: 'user', content: 'hi' }], max_tokens: 8 },
      ctrl.signal,
      () => {},
    );
    assert.equal(postCount, 2);
    assert.equal(res.phase, 'cancelled');
  }
});

test('parseSse holds trailing CR in streaming mode, handles CR-only lines, and joins multi-line data', () => {
  const first = parseSse('event: delta\r\ndata: line one\r', true);
  assert.deepEqual(first.events, []);
  assert.equal(first.rest, 'event: delta\ndata: line one\r');

  const second = parseSse(`${first.rest}\ndata: line two\r\n\r`, true);
  assert.deepEqual(second.events, []);
  assert.equal(second.rest, 'event: delta\ndata: line one\ndata: line two\n\r');

  const third = parseSse(`${second.rest}\n`, true);
  assert.deepEqual(third.events, [{ event: 'delta', data: 'line one\nline two' }]);
  assert.equal(third.rest, '');

  const crOnly = parseSse('event: start\rdata: {"request_id":"r1"}\r\revent: done\r\r');
  assert.deepEqual(crOnly.events, [
    { event: 'start', data: '{"request_id":"r1"}' },
    { event: 'done', data: '' },
  ]);
  assert.equal(crOnly.rest, '');

  const crSplit = parseSse('event: done\r', true);
  assert.deepEqual(crSplit.events, []);
  const crSplitDone = parseSse(`${crSplit.rest}\r`, true);
  assert.deepEqual(crSplitDone.events, []);
  assert.deepEqual(parseSse(crSplitDone.rest, false), {
    events: [{ event: 'done', data: '' }],
    rest: '',
  });
});

test('streamThreadTurn handles split CRLF, CR-only EOF flush, and marks truncated done as cut_off', async (t) => {
  configure({
    mode: 'app',
    apiBase: '/_mw/api/v1',
    basePath: '/',
    managementOrigin: '',
    managementBasePath: '/',
    workbench: null,
  });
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
    return streamThreadTurn('t1', { resource: 'm', content: 'hi', max_tokens: 16 }, new AbortController().signal, () => {});
  };

  const splitCrlf = await run([
    'event: start\r',
    '\ndata: {"request_id":"r1"}\r\n\r',
    '\nevent: delta\r\ndata: {"text":"Hi"}\r\n\r',
    '\nevent: done\r\ndata: {"persisted":false}\r\n\r',
    '\n',
  ]);
  assert.deepEqual([splitCrlf.phase, splitCrlf.text, splitCrlf.persisted], ['done', 'Hi', false]);

  const crOnly = await run(['event: start\rdata: {"request_id":"r2"}\r\r', 'event: done\rdata: {"persisted":true}\r', '\r']);
  assert.deepEqual([crOnly.phase, crOnly.requestId, crOnly.persisted], ['done', 'r2', true]);

  const truncatedLf = await run(['event: start\ndata: {"request_id":"r3"}\n\n', 'event: done\ndata: {}\r\n']);
  assert.equal(truncatedLf.phase, 'cut_off');

  const truncatedCr = await run(['event: start\rdata: {"request_id":"r4"}\r\r', 'event: done\rdata: {}\r']);
  assert.equal(truncatedCr.phase, 'cut_off');
});
