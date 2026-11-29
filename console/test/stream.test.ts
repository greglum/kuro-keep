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
