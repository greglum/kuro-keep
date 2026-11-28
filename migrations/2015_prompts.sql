-- Versioned prompt templates scoped globally or per app, with immutable revisions.

CREATE TABLE prompts (
    id              text PRIMARY KEY CHECK (id ~ '^[a-z0-9][a-z0-9_-]{0,63}$'),
    display_name    text NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 80),
    description     text NOT NULL DEFAULT '' CHECK (char_length(description) <= 500),
    app_id          text REFERENCES apps (id) ON DELETE CASCADE,
    tags            text[] NOT NULL DEFAULT ARRAY[]::text[],
    current_version integer NOT NULL CHECK (current_version >= 1),
    enabled         boolean NOT NULL DEFAULT true,
    created_by      uuid REFERENCES principals (id),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX prompts_scope ON prompts (app_id, enabled, id);

CREATE TABLE prompt_revisions (
    prompt_id          text NOT NULL REFERENCES prompts (id) ON DELETE CASCADE,
    version            integer NOT NULL CHECK (version >= 1),
    system_template    text NOT NULL DEFAULT '',
    user_template      text NOT NULL DEFAULT '',
    variables          jsonb NOT NULL DEFAULT '[]'::jsonb,
    default_model      text,
    default_max_tokens integer CHECK (default_max_tokens IS NULL OR default_max_tokens >= 1),
    created_by         uuid REFERENCES principals (id),
    created_at         timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (prompt_id, version)
);
