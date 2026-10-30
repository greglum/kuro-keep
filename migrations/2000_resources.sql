-- Resources crate: request metadata, the paid-operation ledger, idempotency records, app
-- budgets and corpus grants. Never prompts, results, rows, documents or model text.
-- Corpus content (documents, chunks, vectors) lives in the vector resource's own database.

CREATE TABLE resource_requests (
    id                uuid PRIMARY KEY,
    app_id            text NOT NULL,
    release           text,
    principal_id      uuid NOT NULL,
    resource_id       text NOT NULL,
    resource_revision integer,
    operation         text NOT NULL,
    -- 'started' until the handler or owner task finishes; then 'ok' or an error code.
    outcome           text NOT NULL,
    started_at        timestamptz NOT NULL DEFAULT now(),
    finished_at       timestamptz,
    duration_ms       bigint
);
CREATE INDEX resource_requests_app ON resource_requests (app_id, id);
CREATE INDEX resource_requests_started ON resource_requests (started_at);

-- Allowance per app for each monthly UTC period. No row means no paid work.
CREATE TABLE app_budgets (
    app_id            text PRIMARY KEY REFERENCES apps (id) ON DELETE CASCADE,
    token_limit       bigint NOT NULL CHECK (token_limit >= 0),
    -- NULL means no monetary limit; when set, pricing must be configured on the model.
    cost_limit_micros bigint CHECK (cost_limit_micros >= 0),
    max_concurrent    integer NOT NULL CHECK (max_concurrent > 0),
    updated_by        uuid REFERENCES principals (id),
    updated_at        timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE paid_operations (
    request_id        uuid PRIMARY KEY REFERENCES resource_requests (id),
    app_id            text NOT NULL,
    principal_id      uuid NOT NULL,
    resource_id       text NOT NULL,
    resource_revision integer NOT NULL,
    operation         text NOT NULL CHECK (operation IN ('model.generate', 'model.embed')),
    period            date NOT NULL,
    state             text NOT NULL CHECK (state IN ('reserved', 'dispatched', 'settled', 'released_no_charge', 'unresolved')),
    est_tokens        bigint NOT NULL,
    est_cost_micros   bigint,
    input_tokens      bigint,
    output_tokens     bigint,
    cost_micros       bigint,
    unresolved_reason text,
    reserved_at       timestamptz NOT NULL DEFAULT now(),
    dispatched_at     timestamptz,
    finished_at       timestamptz,
    reconciled_by     uuid REFERENCES principals (id),
    reconcile_reason  text,
    reconciled_at     timestamptz
);
CREATE INDEX paid_operations_period ON paid_operations (app_id, period);
CREATE INDEX paid_operations_open ON paid_operations (app_id, state)
    WHERE state IN ('reserved', 'dispatched', 'unresolved');

-- One row per (app, principal, key). request_hash covers key, operation, input hash and
-- resource revision. Rows live until expires_at (key time + window); a key past its window is
-- refused from its own timestamp, so pruning an expired row cannot make the key new again.
CREATE TABLE idempotency_keys (
    app_id       text NOT NULL,
    principal_id uuid NOT NULL,
    key_hash     text NOT NULL,
    request_hash text NOT NULL,
    request_id   uuid NOT NULL,
    expires_at   timestamptz NOT NULL,
    PRIMARY KEY (app_id, principal_id, key_hash)
);
CREATE INDEX idempotency_keys_expiry ON idempotency_keys (expires_at);

-- Corpus search needs both an app and a user corpus grant; restricted documents also need a
-- document grant for the user. These sit beside the three operation grants in authz.
CREATE TABLE app_corpus_grants (
    app_id      text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    resource_id text NOT NULL REFERENCES resources (id) ON DELETE CASCADE,
    corpus      text NOT NULL,
    granted_by  uuid REFERENCES principals (id),
    granted_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (app_id, resource_id, corpus)
);

CREATE TABLE user_corpus_grants (
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    resource_id  text NOT NULL REFERENCES resources (id) ON DELETE CASCADE,
    corpus       text NOT NULL,
    granted_by   uuid REFERENCES principals (id),
    granted_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (principal_id, resource_id, corpus)
);

CREATE TABLE document_grants (
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    resource_id  text NOT NULL REFERENCES resources (id) ON DELETE CASCADE,
    corpus       text NOT NULL,
    document_id  text NOT NULL,
    granted_by   uuid REFERENCES principals (id),
    granted_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (principal_id, resource_id, corpus, document_id)
);
