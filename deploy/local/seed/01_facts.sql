-- Synthetic facts for the SQL resource, plus the least-privilege reader role. Run as a
-- superuser against the resource database. Idempotent. All data is invented.

CREATE SCHEMA IF NOT EXISTS facts;

CREATE TABLE IF NOT EXISTS facts.regions (
    id   text PRIMARY KEY,
    name text NOT NULL
);

CREATE TABLE IF NOT EXISTS facts.monthly_metrics (
    region_id       text NOT NULL REFERENCES facts.regions (id),
    month           date NOT NULL,
    visits          bigint NOT NULL,
    signups         integer NOT NULL,
    conversion_rate double precision NOT NULL,
    is_forecast     boolean NOT NULL DEFAULT false,
    PRIMARY KEY (region_id, month)
);

-- Not exposed through any view: proves the reader cannot reach base tables.
CREATE TABLE IF NOT EXISTS facts.internal_notes (
    id   serial PRIMARY KEY,
    note text NOT NULL
);

INSERT INTO facts.regions (id, name) VALUES
    ('north', 'Northern Plains'), ('coast', 'Coastal Basin'), ('hills', 'High Hills')
ON CONFLICT (id) DO NOTHING;

INSERT INTO facts.monthly_metrics (region_id, month, visits, signups, conversion_rate, is_forecast) VALUES
    ('north', '2026-07-01', 12040, 301, 0.025, false),
    ('north', '2026-08-01', 13110, 342, 0.026, false),
    ('north', '2026-09-01', 14020, 380, 0.027, true),
    ('coast', '2026-07-01', 22100, 610, 0.028, false),
    ('coast', '2026-08-01', 21480, 588, 0.027, false),
    ('coast', '2026-09-01', 23900, 700, 0.029, true),
    ('hills', '2026-07-01', 4100, 77, 0.019, false),
    ('hills', '2026-08-01', 4520, 90, 0.020, false),
    ('hills', '2026-09-01', 4800, 101, 0.021, true)
ON CONFLICT (region_id, month) DO NOTHING;

INSERT INTO facts.internal_notes (id, note) VALUES (1, 'synthetic internal note, never exposed')
ON CONFLICT (id) DO NOTHING;

CREATE OR REPLACE VIEW facts.v_regions AS
    SELECT id AS region, name FROM facts.regions;

CREATE OR REPLACE VIEW facts.v_region_metrics AS
    SELECT m.region_id AS region, r.name, m.month, m.visits, m.signups, m.conversion_rate, m.is_forecast
      FROM facts.monthly_metrics m JOIN facts.regions r ON r.id = m.region_id;

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'mw_sql_reader') THEN
        CREATE ROLE mw_sql_reader LOGIN NOINHERIT CONNECTION LIMIT 16;
    END IF;
END $$;

ALTER ROLE mw_sql_reader SET default_transaction_read_only = on;
REVOKE ALL ON SCHEMA facts FROM PUBLIC;
REVOKE ALL ON ALL TABLES IN SCHEMA facts FROM mw_sql_reader;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA facts TO mw_sql_reader;
GRANT SELECT ON facts.v_regions, facts.v_region_metrics TO mw_sql_reader;
