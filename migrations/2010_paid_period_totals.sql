-- Settled cost per budget period, kept by ledger.rs in the same statement that makes a paid
-- operation `settled`, so the deployment ceiling reads one row instead of summing the month.
-- A settled row never changes state or cost again; retention deletes only past periods' rows.
CREATE TABLE paid_period_totals (
    period              date PRIMARY KEY,
    settled_cost_micros bigint NOT NULL
);

-- Hold off writers while the backfill reads, so no settle lands between the sum and the commit.
LOCK TABLE paid_operations IN SHARE MODE;
INSERT INTO paid_period_totals (period, settled_cost_micros)
SELECT period, COALESCE(SUM(cost_micros), 0)
  FROM paid_operations
 WHERE state = 'settled'
 GROUP BY period;
