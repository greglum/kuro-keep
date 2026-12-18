-- Optional host-run demo: a protected workbench app with grants for the fixture operator, a
-- budget and corpus grants, after 03_resources.sql. seed.sh runs it when MW_SEED_DEMO_APP=1
-- (enabled in deploy/compose.quickstart.yaml; compose.local.yaml skips it so scripts/e2e-local.sh
-- can create apps and grants through the API). Idempotent. Synthetic only.
--   :'op_issuer' :'op_subject'  the operator principal to grant
--   :'fixture_backup_endpoint'  second model fixture, the fallback target of route chat-demo

-- The header policy is console/middleware-app.json's without strict-transport-security (plain HTTP).
INSERT INTO apps (id, display_name, asset_visibility, header_policy) VALUES (
  'workbench', 'Workbench', 'protected', jsonb_build_object(
    'content-security-policy', 'default-src ''self''; script-src ''self''; style-src ''self''; img-src ''self'' data:; font-src ''self'' data:; connect-src ''self''; frame-ancestors ''none''; base-uri ''none''; form-action ''self''; object-src ''none''',
    'x-frame-options', 'DENY', 'x-content-type-options', 'nosniff', 'referrer-policy', 'no-referrer',
    'cross-origin-opener-policy', 'same-origin', 'permissions-policy', 'camera=(), microphone=(), geolocation=()'))
ON CONFLICT (id) DO NOTHING;

INSERT INTO principals (id, issuer, subject, is_operator)
VALUES ('00000000-0000-4000-8000-000000000001', :'op_issuer', :'op_subject', true)
ON CONFLICT (issuer, subject) DO NOTHING;

-- The fallback target runs as its own process, so stopping the first one shows a real failover.
INSERT INTO resources (id, kind, display_name, current_revision)
VALUES ('fixture-model-backup', 'model', 'Backup model fixture', 1) ON CONFLICT (id) DO NOTHING;
INSERT INTO resource_revisions (resource_id, revision, config, capabilities)
VALUES ('fixture-model-backup', 1, jsonb_build_object(
    'provider', 'http_fixture', 'endpoint', :'fixture_backup_endpoint',
    'generate', jsonb_build_object('model', 'fixture-gen-backup'),
    'pricing', jsonb_build_object('input_micros_per_mtok', 100000, 'output_micros_per_mtok', 400000)),
  ARRAY['model.generate'])
ON CONFLICT DO NOTHING;

INSERT INTO user_app_access (principal_id, app_id)
SELECT p.id, 'workbench' FROM principals p WHERE p.issuer = :'op_issuer' AND p.subject = :'op_subject'
ON CONFLICT DO NOTHING;

INSERT INTO app_resource_grants (app_id, resource_id, operation) VALUES
  ('workbench', 'facts-sql', 'sql.query'), ('workbench', 'docs-vector', 'vector.search'),
  ('workbench', 'docs-vector', 'search.query'), ('workbench', 'fixture-model', 'model.generate'), ('workbench', 'fixture-model', 'model.embed'),
  ('workbench', 'fixture-model-backup', 'model.generate')
ON CONFLICT DO NOTHING;

INSERT INTO user_resource_grants (principal_id, resource_id, operation)
SELECT p.id, g.resource_id, g.operation
  FROM principals p,
       (VALUES ('facts-sql', 'sql.query'), ('docs-vector', 'vector.search'), ('docs-vector', 'search.query'),
               ('fixture-model', 'model.generate'), ('fixture-model', 'model.embed'),
               ('fixture-model-backup', 'model.generate')) AS g (resource_id, operation)
 WHERE p.issuer = :'op_issuer' AND p.subject = :'op_subject'
ON CONFLICT DO NOTHING;

INSERT INTO app_budgets (app_id, token_limit, cost_limit_micros, max_concurrent)
VALUES ('workbench', 200000, 1000000, 4) ON CONFLICT (app_id) DO NOTHING;

INSERT INTO app_corpus_grants (app_id, resource_id, corpus) VALUES ('workbench', 'docs-vector', 'handbook')
ON CONFLICT DO NOTHING;
INSERT INTO user_corpus_grants (principal_id, resource_id, corpus)
SELECT p.id, 'docs-vector', 'handbook' FROM principals p WHERE p.issuer = :'op_issuer' AND p.subject = :'op_subject'
ON CONFLICT DO NOTHING;

INSERT INTO guardrail_policies (id, display_name, app_id, stage, action, priority, enabled, rules)
VALUES (
  'pii-redact-demo',
  'Demo PII Redaction',
  'workbench',
  'input',
  'redact',
  100,
  true,
  '[{"kind":"pii","kinds":["email","phone","ssn"]}]'::jsonb
)
ON CONFLICT (id) DO NOTHING;

INSERT INTO prompts (id, display_name, description, app_id, tags, current_version, enabled)
VALUES (
  'handbook-brief',
  'Handbook Brief',
  'Summarize synthetic handbook policy topics with structured defaults.',
  'workbench',
  ARRAY['demo', 'handbook'],
  1,
  true
)
ON CONFLICT (id) DO NOTHING;

INSERT INTO prompt_revisions (
  prompt_id, version, system_template, user_template, variables, default_model, default_max_tokens
)
VALUES (
  'handbook-brief',
  1,
  'Answer concisely using verified facts only.',
  'Summarize key points about {{topic}}.',
  '[{"name":"topic","required":true,"default":"remote work","description":"Handbook subject"}]'::jsonb,
  'fixture-model',
  256
)
ON CONFLICT (prompt_id, version) DO NOTHING;

INSERT INTO model_routes (id, display_name, app_id, strategy, targets, enabled)
VALUES (
  'chat-demo',
  'Demo Chat Alias',
  'workbench',
  'failover',
  '[{"resource_id":"fixture-model","weight":100},{"resource_id":"fixture-model-backup","weight":100}]'::jsonb,
  true
)
ON CONFLICT (id) DO NOTHING;
