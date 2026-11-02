-- Settled tokens and cost per app and budget period, kept by ledger.rs in the same statement that
-- makes a paid operation `settled`. An app's reservation reads its own row instead of summing the
-- month's settled rows; the deployment ceiling sums the period's rows, one per app. This replaces
-- 2010's per-period cost total. A settled row never changes state, tokens or cost again;
-- retention does not prune this table: it grows by one row per app per month.
CREATE TABLE paid_app_period_totals (
    app_id              text NOT NULL,
    period              date NOT NULL,
    settled_tokens      bigint NOT NULL,
    settled_cost_micros bigint NOT NULL,
    PRIMARY KEY (app_id, period)
);
CREATE INDEX paid_app_period_totals_period ON paid_app_period_totals (period);

-- Hold off writers while the backfill reads, so no settle lands between the sum and the commit.
LOCK TABLE paid_operations IN SHARE MODE;
INSERT INTO paid_app_period_totals (app_id, period, settled_tokens, settled_cost_micros)
SELECT app_id, period,
       COALESCE(SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0)), 0),
       COALESCE(SUM(COALESCE(cost_micros, 0)), 0)
  FROM paid_operations
 WHERE state = 'settled'
 GROUP BY app_id, period;

DROP TABLE paid_period_totals;
