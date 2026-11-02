import { test } from 'node:test';
import assert from 'node:assert/strict';
import { parseConfig } from '../src/lib/config.ts';

test('config paths must stay on this origin', (t) => {
  // parseConfig falls back to the document's own directory for the base path.
  Object.defineProperty(globalThis, 'document', { configurable: true, value: { baseURI: 'https://console.test/platform/' } });
  t.after(() => delete (globalThis as { document?: unknown }).document);
  for (const bad of ['//evil.test/', '/\\evil.test/', '/\t/evil.test/', 'https://evil.test/', 'relative/']) {
    const c = parseConfig({ basePath: bad, managementBasePath: bad, apiBase: bad });
    assert.equal(c.basePath, '/platform/', bad);
    assert.equal(c.managementBasePath, '/', bad);
    assert.equal(c.apiBase, '/api/v1', bad);
  }
  const ok = parseConfig({ mode: 'app', basePath: '/console', managementBasePath: '/m/', apiBase: '/_mw/api/v1/' });
  assert.deepEqual([ok.basePath, ok.managementBasePath, ok.apiBase], ['/console/', '/m/', '/_mw/api/v1']);
});
