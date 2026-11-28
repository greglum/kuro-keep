-- SEMOSS-inspired guardrail policies, metadata-only hit log, and rolling lockouts.
-- Policies never store raw prompt/output text in hits; locks block compromised or abusive callers.

CREATE TABLE guardrail_policies (
    id           text PRIMARY KEY CHECK (id ~ '^[a-z0-9][a-z0-9_-]{0,63}$'),
    display_name text NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 80),
    app_id       text REFERENCES apps (id) ON DELETE CASCADE,
    stage        text NOT NULL CHECK (stage IN ('input', 'output', 'both')),
    action       text NOT NULL CHECK (action IN ('block', 'redact', 'audit')),
    priority     integer NOT NULL DEFAULT 100 CHECK (priority BETWEEN 0 AND 10000),
    enabled      boolean NOT NULL DEFAULT true,
    rules        jsonb NOT NULL,
    hit_limit    jsonb,
    created_by   uuid REFERENCES principals (id),
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX guardrail_policies_scope ON guardrail_policies (enabled, app_id, priority, id);

CREATE TABLE guardrail_hits (
    id           uuid PRIMARY KEY,
    policy_id    text NOT NULL REFERENCES guardrail_policies (id) ON DELETE CASCADE,
    request_id   uuid,
    app_id       text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    api_key_id   uuid REFERENCES api_keys (id) ON DELETE SET NULL,
    stage        text NOT NULL CHECK (stage IN ('input', 'output')),
    rule_kind    text NOT NULL,
    action       text NOT NULL CHECK (action IN ('block', 'redact', 'audit')),
    match_count  integer NOT NULL CHECK (match_count >= 1),
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX guardrail_hits_window ON guardrail_hits (policy_id, principal_id, app_id, created_at DESC);
CREATE INDEX guardrail_hits_created ON guardrail_hits (created_at DESC, id DESC);

CREATE TABLE guardrail_locks (
    id           uuid PRIMARY KEY,
    policy_id    text NOT NULL REFERENCES guardrail_policies (id) ON DELETE CASCADE,
    app_id       text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    reason       text NOT NULL,
    locked_until timestamptz NOT NULL,
    cleared_at   timestamptz,
    cleared_by   uuid REFERENCES principals (id),
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX guardrail_locks_active
    ON guardrail_locks (principal_id, app_id, locked_until DESC)
    WHERE cleared_at IS NULL;
