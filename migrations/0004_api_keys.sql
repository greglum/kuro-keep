-- Kernel-level virtual API keys for programmatic gateway authentication (/v1/*).
-- Keys bind a (principal, app) pair with operation scopes, optional per-key RPM,
-- optional monthly microdollar cap, and expiration/revocation timestamps.

CREATE TABLE api_keys (
    id                    uuid PRIMARY KEY,
    name                  text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 80),
    key_prefix            text NOT NULL UNIQUE CHECK (key_prefix ~ '^kgk_[A-Za-z0-9_-]{8}$'),
    secret_hash           text NOT NULL CHECK (secret_hash ~ '^[0-9a-f]{64}$'),
    principal_id          uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    app_id                text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    scopes                text[] NOT NULL DEFAULT ARRAY['model.generate', 'model.embed']::text[],
    rpm_limit             integer CHECK (rpm_limit IS NULL OR (rpm_limit >= 1 AND rpm_limit <= 100000)),
    monthly_budget_micros bigint CHECK (monthly_budget_micros IS NULL OR monthly_budget_micros >= 0),
    expires_at            timestamptz,
    revoked_at            timestamptz,
    last_used_at          timestamptz,
    created_by            uuid REFERENCES principals (id),
    created_at            timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX api_keys_app_created ON api_keys (app_id, created_at DESC, id DESC);
CREATE INDEX api_keys_principal ON api_keys (principal_id, created_at DESC);
