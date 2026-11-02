import { test } from 'node:test';
import assert from 'node:assert/strict';
import { pricingRule } from '../src/management/pricingRule.ts';

const conn = (base_url: string, patch: Record<string, unknown> = {}) =>
  ({
    id: 'c',
    display_name: 'C',
    protocol: 'openai_compatible',
    preset: null,
    base_url,
    region: null,
    api_version: null,
    auth: { kind: 'none' },
    allow_private_network: true,
    enabled: true,
    ...patch,
  }) as never;

test('pricing is optional only for a keyless private OpenAI-compatible connection', () => {
  assert.equal(pricingRule(conn('http://10.0.0.5:8000/v1')), 'optional');
  assert.equal(pricingRule(conn('http://10.0.0.5/v1', { protocol: 'anthropic' })), 'required');
  assert.equal(pricingRule(conn('http://10.0.0.5/v1', { allow_private_network: false })), 'required');
  assert.equal(pricingRule(conn('http://10.0.0.5/v1', { auth: { kind: 'bearer' } })), 'required');
  assert.equal(pricingRule(conn('not a url')), 'required');
  assert.equal(pricingRule(conn('http://llm.internal/v1')), 'server');
});

test('pricingRule reads IPv4 and IPv6 literals as the server does', () => {
  const cases: [string, string][] = [
    ['http://127.0.0.1', 'optional'],
    ['http://172.16.0.1', 'optional'],
    ['http://172.32.0.1', 'required'],
    ['http://192.168.1.1', 'optional'],
    ['http://100.64.0.1', 'optional'],
    ['http://100.128.0.1', 'required'],
    ['http://8.8.8.8', 'required'],
    ['http://0x0a000001', 'optional'],
    ['http://[::1]', 'optional'],
    ['http://[fd12::1]', 'optional'],
    ['http://[fd00:ec2::254]', 'required'],
    ['http://[2001:db8::1]', 'required'],
    ['http://[::ffff:10.0.0.1]', 'optional'],
    ['http://[::ffff:8.8.8.8]', 'required'],
    ['http://[64:ff9b::192.168.0.1]', 'optional'],
    ['http://[64:ff9b::8.8.8.8]', 'required'],
  ];
  for (const [url, rule] of cases) assert.equal(pricingRule(conn(url)), rule, `${url} (${new URL(url).hostname})`);
});
