-- responses_owner_created_idx (app_id, principal_id, created_at DESC, id DESC)
-- (migrations/2022_responses.sql:39-40) has no remaining read path. Point and chain lookups
-- in crates/resources/src/responses_gateway/{store,chain}.rs use responses_pkey and
-- UNIQUE (app_id, principal_id, id). Retention in crates/resources/src/retention.rs
-- uses responses_created_at_idx for age filters and responses_prev_idx for child lookups.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

-- Migrations run in a transaction, where DROP INDEX CONCURRENTLY is not allowed. The plain drop
-- takes ACCESS EXCLUSIVE on responses until commit. lock_timeout limits the wait for the lock,
-- and statement_timeout limits the drop statement.
-- squawk-ignore require-concurrent-index-deletion
DROP INDEX IF EXISTS responses_owner_created_idx;
