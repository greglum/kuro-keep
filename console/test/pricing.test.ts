import { test } from 'node:test';
import assert from 'node:assert/strict';
import { exactDollars } from '../src/management/accountingBody.ts';
import { modelConfig } from '../src/management/modelConfig.ts';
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

test('modelConfig includes optional cache and reasoning rates only when set and rejects partial pricing', () => {
  const mkForm = (fields: Record<string, string>) => {
    const fd = new FormData();
    for (const [k, v] of Object.entries(fields)) fd.set(k, v);
    return fd;
  };
  const choices = {
    caps: ['model.generate' as const],
    connection: 'openai-main',
    provider: null,
    decide: { kind: 'score' as const, labels: [], fields: [], prompt: '' },
    needsPricing: true,
  };
  const full = modelConfig(
    mkForm({
      generate_model: 'gpt-4.1',
      price_in: '3',
      price_out: '15',
      price_cache_read: '0.3',
      price_cache_write: '3.75',
      price_reasoning: '20',
    }),
    choices,
  );
  assert.ok('config' in full);
  assert.deepEqual(full.config['pricing'], {
    input_micros_per_mtok: 3_000_000,
    output_micros_per_mtok: 15_000_000,
    cache_read_micros_per_mtok: 300_000,
    cache_write_micros_per_mtok: 3_750_000,
    reasoning_micros_per_mtok: 20_000_000,
  });

  const partial = modelConfig(
    mkForm({ generate_model: 'gpt-4.1', price_cache_read: '0.3' }),
    { ...choices, needsPricing: false },
  );
  assert.ok('problem' in partial);

  // Float math made this 124; the typed decimal rounds half up to 125, like the accounting forms.
  const exact = modelConfig(mkForm({ generate_model: 'm', price_in: '0.0001245', price_out: '1e-6' }), choices);
  assert.ok('config' in exact);
  assert.deepEqual(exact.config['pricing'], { input_micros_per_mtok: 125, output_micros_per_mtok: 1 });
  // A stored price shown in the form and saved unchanged keeps every micro, up to the largest exact one.
  for (const stored of [8589934592000019, 9007199254000001, Number.MAX_SAFE_INTEGER]) {
    const kept = modelConfig(mkForm({ generate_model: 'm', price_in: exactDollars(stored, ''), price_out: '1' }), choices);
    assert.ok('config' in kept);
    assert.equal((kept.config['pricing'] as Record<string, number>)['input_micros_per_mtok'], stored);
  }
  for (const bad of ['abc', '-1', '-0.0000001', '1e300', '9007199254.740992'])
    assert.ok('problem' in modelConfig(mkForm({ generate_model: 'm', price_in: bad, price_out: '1' }), choices), bad);
});
