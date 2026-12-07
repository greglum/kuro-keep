SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
-- Replacing this small operator config check constraint inside the migration transaction to add lowest_latency.
-- squawk-ignore ban-drop-constraint
ALTER TABLE model_routes DROP CONSTRAINT model_routes_strategy_check;
-- Migrations run inside a sqlx transaction; model_routes is a small operator config table
-- and lock_timeout/statement_timeout bound the validation lock.
-- squawk-ignore constraint-missing-not-valid
ALTER TABLE model_routes ADD CONSTRAINT model_routes_strategy_check
    CHECK (strategy IN ('failover', 'weighted', 'lowest_latency'));
