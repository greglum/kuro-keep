-- paid_operations_period (app_id, period) (migrations/2000_resources.sql:55) has no remaining
-- read path. Monthly app totals read paid_app_period_totals. Open and unresolved holds use the
-- partial index paid_operations_open, and per-principal monthly totals use
-- paid_operations_principal_period_idx. Retention filters by state and period without app_id.
-- The index adds write and vacuum maintenance cost without a read benefit.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

-- Migrations run in a transaction, where DROP INDEX CONCURRENTLY is not allowed. The plain drop
-- takes ACCESS EXCLUSIVE on paid_operations until commit; it only removes the index, and
-- lock_timeout bounds the wait for that lock.
-- squawk-ignore require-concurrent-index-deletion
DROP INDEX IF EXISTS paid_operations_period;
