-- Access-owned records: server-side sessions and pending OIDC login flows.
-- Tokens are stored only as SHA-256 hex digests; the browser holds the random value.

CREATE TABLE sessions (
    id           uuid PRIMARY KEY,
    token_hash   text NOT NULL UNIQUE,
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    kind         text NOT NULL CHECK (kind IN ('management', 'app', 'preview')),
    app_id       text REFERENCES apps (id) ON DELETE CASCADE,
    host         text NOT NULL,
    csrf_token   text NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    expires_at   timestamptz NOT NULL,
    last_seen_at timestamptz NOT NULL DEFAULT now(),
    revoked_at   timestamptz,
    CHECK ((kind = 'app') = (app_id IS NOT NULL) OR kind = 'preview')
);
CREATE INDEX sessions_expires_at ON sessions (expires_at);
CREATE INDEX sessions_principal ON sessions (principal_id);

-- One row per started login. Consumed with DELETE ... RETURNING, so each is single use.
CREATE TABLE login_flows (
    state_hash    text PRIMARY KEY,
    -- Hash of the random value in the short-lived login cookie: binds the flow to the browser.
    binding_hash  text NOT NULL,
    nonce         text NOT NULL,
    pkce_verifier text NOT NULL,
    return_to     text NOT NULL,
    host          text NOT NULL,
    kind          text NOT NULL CHECK (kind IN ('management', 'app')),
    app_id        text,
    created_at    timestamptz NOT NULL DEFAULT now(),
    expires_at    timestamptz NOT NULL
);
CREATE INDEX login_flows_expires_at ON login_flows (expires_at);
