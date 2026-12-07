SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
ALTER TABLE resource_requests ADD COLUMN route_id text;
ALTER TABLE resource_requests ADD COLUMN parent_request_id uuid;
-- Migrations run inside a sqlx transaction, where CREATE INDEX CONCURRENTLY is disallowed.
-- parent_request_id starts NULL on existing rows so the partial index starts empty, and
-- lock_timeout/statement_timeout bound the SHARE lock on resource_requests.
-- squawk-ignore require-concurrent-index-creation
CREATE INDEX resource_requests_parent_idx ON resource_requests (parent_request_id) WHERE parent_request_id IS NOT NULL;
-- Index guardrail_hits lookup by request_id for diagnostic chain queries;
-- lock_timeout/statement_timeout bound the SHARE lock inside the migration transaction.
-- squawk-ignore require-concurrent-index-creation
CREATE INDEX guardrail_hits_request_idx ON guardrail_hits (request_id, created_at, id) WHERE request_id IS NOT NULL;
