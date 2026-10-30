-- The three demo resources (SQL, vector, model fixture) as control records. Run with psql
-- against the control database (seed.sh passes the variables). Idempotent. Synthetic only.
--   :'fixture_endpoint'  deterministic model provider base URL
--   :'facts_ref'         secret reference to the mw_sql_reader URL
--   :'vector_ref'        secret reference to the mw_vector_reader URL

CREATE TEMP TABLE seed_resources (id text, kind text, display_name text, config jsonb, caps text[]);
INSERT INTO seed_resources VALUES
  ('facts-sql', 'sql', 'Synthetic regional facts', jsonb_build_object(
      'database_url', :'facts_ref', 'schema', 'facts', 'max_rows', 200, 'timeout_ms', 2000,
      'operations', jsonb_build_array(
        jsonb_build_object('name', 'regions', 'sql', 'SELECT region, name FROM v_regions ORDER BY region'),
        jsonb_build_object('name', 'region_metrics',
          'sql', 'SELECT region, name, month, visits, signups, conversion_rate, is_forecast FROM v_region_metrics WHERE region = $1 ORDER BY month',
          'params', jsonb_build_array(jsonb_build_object('name', 'region', 'type', 'text', 'required', true, 'max_len', 32))))),
   ARRAY['sql.query']),
  ('docs-vector', 'vector', 'Synthetic field handbook', jsonb_build_object(
      'database_url', :'vector_ref', 'schema', 'vec', 'max_matches', 8),
   ARRAY['vector.search', 'search.query']),
  ('fixture-model', 'model', 'Deterministic model fixture', jsonb_build_object(
      'provider', 'http_fixture', 'endpoint', :'fixture_endpoint',
      'generate', jsonb_build_object('model', 'fixture-gen'),
      'embed', jsonb_build_object('model', 'fixture-embed', 'version', '1', 'dimensions', 64),
      'pricing', jsonb_build_object('input_micros_per_mtok', 100000, 'output_micros_per_mtok', 400000)),
   ARRAY['model.generate', 'model.embed']);

INSERT INTO resources (id, kind, display_name, current_revision)
SELECT id, kind, display_name, 1 FROM seed_resources ON CONFLICT (id) DO NOTHING;
INSERT INTO resource_revisions (resource_id, revision, config, capabilities)
SELECT id, 1, config, caps FROM seed_resources ON CONFLICT DO NOTHING;
