SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

ALTER TABLE paid_operations
    ADD COLUMN recovery_tokens bigint,
    ADD COLUMN recovery_cost_micros bigint;
