-- Round 5a search tiers: `search.query` is the one search operation for every store, granted on
-- vector resources beside the original `vector.search` (which keeps serving the old route).
-- Vector stores reached over HTTP (Qdrant, OpenSearch, Elasticsearch, Chroma) are connections.

ALTER TABLE app_resource_grants DROP CONSTRAINT app_resource_grants_operation_check;
ALTER TABLE app_resource_grants ADD CONSTRAINT app_resource_grants_operation_check
    CHECK (operation IN ('sql.query', 'vector.search', 'search.query', 'model.generate', 'model.embed', 'model.decide'));

ALTER TABLE user_resource_grants DROP CONSTRAINT user_resource_grants_operation_check;
ALTER TABLE user_resource_grants ADD CONSTRAINT user_resource_grants_operation_check
    CHECK (operation IN ('sql.query', 'vector.search', 'search.query', 'model.generate', 'model.embed', 'model.decide'));

-- Every existing `vector.search` grant also grants `search.query` on the same resource, so apps and
-- people who could search keep searching on the new route. Additive only: the `vector.search` rows
-- are never changed or deleted. Corpus and document grants are keyed by resource and unchanged.
INSERT INTO app_resource_grants (app_id, resource_id, operation, granted_by, granted_at)
SELECT app_id, resource_id, 'search.query', granted_by, granted_at
  FROM app_resource_grants WHERE operation = 'vector.search'
ON CONFLICT DO NOTHING;

INSERT INTO user_resource_grants (principal_id, resource_id, operation, granted_by, granted_at)
SELECT principal_id, resource_id, 'search.query', granted_by, granted_at
  FROM user_resource_grants WHERE operation = 'vector.search'
ON CONFLICT DO NOTHING;

-- Admission also checks a revision's stored capabilities: pgvector revisions (no store
-- `connection`) saved before this migration list only `vector.search`, so they gain
-- `search.query`, which they serve. Idempotent; store revisions do not exist yet.
UPDATE resource_revisions v
   SET capabilities = array_append(v.capabilities, 'search.query')
  FROM resources r
 WHERE r.id = v.resource_id AND r.kind = 'vector'
   AND NOT (v.config ? 'connection')
   AND NOT ('search.query' = ANY (v.capabilities));

ALTER TABLE connections DROP CONSTRAINT connections_protocol_check;
ALTER TABLE connections ADD CONSTRAINT connections_protocol_check
    CHECK (protocol IN ('openai_compatible', 'bedrock', 'anthropic', 'gemini', 'cohere',
                        'qdrant', 'opensearch', 'elasticsearch', 'chroma'));
