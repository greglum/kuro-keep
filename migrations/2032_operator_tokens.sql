SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

-- Scoped bearer tokens (`kko_...`) for operator CLI and automation on the management origin.
CREATE TABLE operator_tokens (
    id           uuid PRIMARY KEY,
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    name         text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 80),
    token_prefix text NOT NULL UNIQUE CHECK (token_prefix ~ '^kko_[A-Za-z0-9_-]{8}$'),
    secret_hash  text NOT NULL CHECK (secret_hash ~ '^[0-9a-f]{64}$'),
    scopes       text[] NOT NULL CHECK (cardinality(scopes) >= 1),
    expires_at   timestamptz NOT NULL,
    revoked_at   timestamptz,
    last_used_at timestamptz,
    created_by   uuid REFERENCES principals (id),
    created_at   timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX operator_tokens_principal_created ON operator_tokens (principal_id, created_at DESC, id DESC);
CREATE INDEX operator_tokens_expires_at ON operator_tokens (expires_at) WHERE revoked_at IS NULL;
CREATE INDEX operator_tokens_revoked_at ON operator_tokens (revoked_at) WHERE revoked_at IS NOT NULL;
