-- resource_requests_api_key (api_key_id, started_at DESC) WHERE api_key_id IS NOT NULL
-- (migrations/2013_request_api_key.sql) already covers api_key_id lookups with the same predicate.
-- resource_requests_api_key_idx (migrations/2017_usage_quotas.sql) only adds write and storage
-- cost on resource_requests.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

-- Migrations run in a transaction, where DROP INDEX CONCURRENTLY is not allowed. The plain drop
-- takes ACCESS EXCLUSIVE on resource_requests until commit; it only removes the index, and
-- lock_timeout bounds the wait for that lock.
-- squawk-ignore require-concurrent-index-deletion
DROP INDEX IF EXISTS resource_requests_api_key_idx;
