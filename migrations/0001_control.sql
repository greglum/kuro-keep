-- Kernel-owned control records: principals, apps, resources and the three grant tables.
-- Resource credentials are references inside revision config, never values.

CREATE TABLE principals (
    id            uuid PRIMARY KEY,
    issuer        text NOT NULL,
    subject       text NOT NULL,
    display_name  text,
    is_operator   boolean NOT NULL DEFAULT false,
    created_at    timestamptz NOT NULL DEFAULT now(),
    last_login_at timestamptz,
    UNIQUE (issuer, subject)
);

CREATE TABLE apps (
    id               text PRIMARY KEY CHECK (id ~ '^[a-z][a-z0-9-]{1,39}$'),
    display_name     text NOT NULL,
    enabled          boolean NOT NULL DEFAULT true,
    asset_visibility text NOT NULL DEFAULT 'protected' CHECK (asset_visibility IN ('public', 'protected')),
    -- Response header policy (CSP, frame policy, HSTS) set by an operator.
    header_policy    jsonb NOT NULL DEFAULT '{}'::jsonb,
    active_release   text,
    release_version  bigint NOT NULL DEFAULT 0,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE app_publishers (
    app_id       text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    granted_by   uuid REFERENCES principals (id),
    granted_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (app_id, principal_id)
);

CREATE TABLE user_app_access (
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    app_id       text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    granted_by   uuid REFERENCES principals (id),
    granted_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (principal_id, app_id)
);

CREATE TABLE resources (
    id               text PRIMARY KEY CHECK (id ~ '^[a-z][a-z0-9-]{1,39}$'),
    kind             text NOT NULL CHECK (kind IN ('sql', 'vector', 'model')),
    display_name     text NOT NULL,
    enabled          boolean NOT NULL DEFAULT true,
    current_revision integer NOT NULL DEFAULT 1,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE resource_revisions (
    resource_id  text NOT NULL REFERENCES resources (id) ON DELETE CASCADE,
    revision     integer NOT NULL,
    config       jsonb NOT NULL,
    capabilities text[] NOT NULL,
    created_by   uuid REFERENCES principals (id),
    created_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (resource_id, revision)
);

CREATE TABLE app_resource_grants (
    app_id      text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    resource_id text NOT NULL REFERENCES resources (id) ON DELETE CASCADE,
    operation   text NOT NULL CHECK (operation IN ('sql.query', 'vector.search', 'model.generate', 'model.embed')),
    granted_by  uuid REFERENCES principals (id),
    granted_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (app_id, resource_id, operation)
);

CREATE TABLE user_resource_grants (
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    resource_id  text NOT NULL REFERENCES resources (id) ON DELETE CASCADE,
    operation    text NOT NULL CHECK (operation IN ('sql.query', 'vector.search', 'model.generate', 'model.embed')),
    granted_by   uuid REFERENCES principals (id),
    granted_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (principal_id, resource_id, operation)
);

CREATE TABLE audit_events (
    id              bigserial PRIMARY KEY,
    at              timestamptz NOT NULL DEFAULT now(),
    actor_principal uuid,
    action          text NOT NULL,
    target_kind     text NOT NULL,
    target_id       text NOT NULL,
    outcome         text NOT NULL CHECK (outcome IN ('success', 'refused', 'failed')),
    request_id      uuid,
    detail          jsonb NOT NULL DEFAULT '{}'::jsonb
);
CREATE INDEX audit_events_at ON audit_events (at);
CREATE INDEX audit_events_target ON audit_events (target_kind, target_id, at);
