import { test } from 'node:test';
import assert from 'node:assert/strict';
import { apiKeyStatus, buildApiKeyBody } from '../src/management/apiKeyBody.ts';

const baseDraft = {
  name: 'SDK key',
  app_id: 'workbench',
  principal_id: 'u1',
  generate: true,
  embed: false,
  sqlQuery: false,
  searchQuery: false,
  vectorSearch: false,
  rpm: '',
  monthlyUsd: '',
  expiresDays: '',
};

test('buildApiKeyBody builds valid payload with model and MCP scopes and converts USD to microdollars', () => {
  const res = buildApiKeyBody({
    ...baseDraft,
    name: '  Production Bot  ',
    embed: true,
    sqlQuery: true,
    searchQuery: true,
    vectorSearch: true,
    mcpCall: true,
    rpm: '120',
    tpm: '250000',
    monthlyUsd: '12.50',
    expiresDays: '90',
  });
  assert.equal(res.ok, true);
  if (res.ok) {
    assert.deepEqual(res.body, {
      name: 'Production Bot',
      app_id: 'workbench',
      principal_id: 'u1',
      scopes: ['model.generate', 'model.embed', 'sql.query', 'search.query', 'vector.search', 'mcp.call'],
      rpm_limit: 120,
      tpm_limit: 250000,
      monthly_budget_micros: 12_500_000,
      expires_in_days: 90,
    });
  }
});

test('buildApiKeyBody rejects missing fields, control characters, empty scopes, and out-of-range limits', () => {
  assert.equal(buildApiKeyBody({ ...baseDraft, name: '   ' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, name: 'bad\nkey' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, app_id: '' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, principal_id: '' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, generate: false, embed: false }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, rpm: '0' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, rpm: '100001' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, tpm: '0' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, tpm: '100000001' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, tpm: '12.5' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, monthlyUsd: '-1' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, expiresDays: '0' }).ok, false);
  assert.equal(buildApiKeyBody({ ...baseDraft, expiresDays: '3651' }).ok, false);
});

test('apiKeyStatus distinguishes Active, Expired, and Revoked', () => {
  const now = Date.parse('2026-11-28T00:00:00Z');
  assert.equal(apiKeyStatus({ revoked_at: null, expires_at: null }, now), 'Active');
  assert.equal(apiKeyStatus({ revoked_at: null, expires_at: '2026-12-01T00:00:00Z' }, now), 'Active');
  assert.equal(apiKeyStatus({ revoked_at: null, expires_at: '2026-11-27T00:00:00Z' }, now), 'Expired');
  assert.equal(
    apiKeyStatus({ revoked_at: '2026-11-20T00:00:00Z', expires_at: '2026-12-01T00:00:00Z' }, now),
    'Revoked',
  );
});
