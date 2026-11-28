-- Group/team RBAC: named groups, manual + OIDC-synced memberships, and group grants for apps,
-- resources, and vector corpora. Revocation deletes rows directly so the next request sees it.

CREATE TABLE groups (
    id text PRIMARY KEY CHECK (id ~ '^[a-z][a-z0-9-]{1,39}$'),
    display_name text NOT NULL CHECK (char_length(trim(display_name)) BETWEEN 1 AND 200),
    created_by uuid REFERENCES principals(id),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE group_members (
    group_id text NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    principal_id uuid NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    source text NOT NULL DEFAULT 'manual' CHECK (source IN ('manual', 'oidc')),
    added_by uuid REFERENCES principals(id),
    added_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (group_id, principal_id)
);

CREATE INDEX group_members_principal_idx ON group_members (principal_id, group_id);

CREATE TABLE group_app_access (
    group_id text NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    app_id text NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    granted_by uuid REFERENCES principals(id),
    granted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (group_id, app_id)
);

CREATE INDEX group_app_access_granted ON group_app_access (granted_at, group_id, app_id);
CREATE INDEX group_app_access_app_idx ON group_app_access (app_id, group_id);

CREATE TABLE group_resource_grants (
    group_id text NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    resource_id text NOT NULL REFERENCES resources(id) ON DELETE CASCADE,
    operation text NOT NULL,
    granted_by uuid REFERENCES principals(id),
    granted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (group_id, resource_id, operation)
);

CREATE INDEX group_resource_grants_granted ON group_resource_grants (granted_at, group_id, resource_id, operation);
CREATE INDEX group_resource_grants_res_op_idx ON group_resource_grants (resource_id, operation, group_id);

CREATE TABLE group_corpus_grants (
    group_id text NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    resource_id text NOT NULL REFERENCES resources(id) ON DELETE CASCADE,
    corpus text NOT NULL CHECK (char_length(corpus) BETWEEN 1 AND 64),
    granted_by uuid REFERENCES principals(id),
    granted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (group_id, resource_id, corpus)
);

CREATE INDEX group_corpus_grants_res_corpus_idx ON group_corpus_grants (resource_id, corpus, group_id);
