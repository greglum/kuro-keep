-- Model routing aliases supporting priority failover and weighted random distribution
-- across granted model resources.

CREATE TABLE model_routes (
    id           text PRIMARY KEY CHECK (id ~ '^[a-z0-9][a-z0-9_-]{0,63}$'),
    display_name text NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 80),
    app_id       text REFERENCES apps (id) ON DELETE CASCADE,
    strategy     text NOT NULL CHECK (strategy IN ('failover', 'weighted')),
    targets      jsonb NOT NULL,
    enabled      boolean NOT NULL DEFAULT true,
    created_by   uuid REFERENCES principals (id),
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX model_routes_scope ON model_routes (enabled, app_id, id);
