import { test } from 'node:test';
import assert from 'node:assert/strict';
import { groupFor, providerOf, resourceHref } from '../src/management/catalog.ts';
import { presetOf } from '../src/management/connectionPresets.ts';
import { storeTemplate } from '../src/management/resourceConfig.ts';
import { setPromptVar } from '../src/app/promptPickerVars.ts';

const resource = (kind: 'model' | 'sql' | 'vector', capabilities: string[], config?: Record<string, unknown>) => ({
  id: 'r',
  kind,
  display_name: 'R',
  enabled: true,
  current_revision: 1,
  capabilities,
  ...(config ? { config } : {}),
});

test('groupFor maps old kind routes and falls back to language models', () => {
  assert.equal(groupFor('model').id, 'language');
  assert.equal(groupFor('vector').id, 'search');
  assert.equal(groupFor('decision').id, 'decision');
  assert.equal(groupFor('nope').id, 'language');
  assert.equal(groupFor(undefined).id, 'language');
});

test('resourceHref lists a resource under its first capability group, then its kind', () => {
  assert.equal(resourceHref(resource('model', ['model.embed', 'model.decide'])), '#/resources/embedding');
  assert.equal(resourceHref(resource('model', ['model.decide'])), '#/resources/decision');
  assert.equal(resourceHref(resource('vector', [])), '#/resources/search');
  assert.equal(resourceHref(resource('sql', ['sql.query'])), '#/resources/sql');
});

test('providerOf names the engine, the connection, or why it is not known', () => {
  const conn = { id: 'c1', protocol: 'qdrant', preset: null };
  const connections = new Map([['c1', conn]]) as never;
  const none = new Map() as never;
  assert.equal(providerOf(resource('sql', [], { engine: 'mysql' }), none), 'MySQL / MariaDB');
  assert.equal(providerOf(resource('vector', []), none), 'pgvector');
  assert.equal(providerOf(resource('vector', [], { connection: 'c1' }), connections), presetOf(conn as never).label);
  assert.equal(providerOf(resource('vector', [], { connection: 'gone' }), none), 'Unknown connection');
  assert.equal(providerOf(resource('vector', [], { connection: 'gone' }), none, true), 'Connections did not load');
  assert.equal(providerOf(resource('model', [], { connection: 'gone' }), none, true), 'Connections did not load');
  assert.equal(providerOf(resource('model', [], { connection: 'c1' }), connections), presetOf(conn as never).label);
  assert.equal(providerOf(resource('model', [], { provider: 'bedrock' }), none), 'Amazon Bedrock');
  assert.equal(providerOf(resource('model', []), none), 'Unknown provider');
});

test('groupFor, storeTemplate, and setPromptVar handle prototype-colliding keys safely', () => {
  const protoKeys = ['__proto__', 'constructor', 'toString', 'valueOf', 'hasOwnProperty'];
  const defaultTemplate = storeTemplate(undefined);
  for (const key of protoKeys) {
    assert.equal(groupFor(key).id, 'language', key);
    assert.deepEqual(storeTemplate(key), defaultTemplate, key);
    const updated = setPromptVar({}, key, `safe-${key}`);
    assert.equal(Object.hasOwn(updated, key), true, key);
    assert.equal(updated[key], `safe-${key}`, key);
    assert.equal(Object.getPrototypeOf(updated), Object.prototype, key);
  }
});
