-- Provider connections: where a model resource's requests go and how they authenticate.
-- A resource revision names a connection by id; vendor and hosting live here, not in the
-- resource. `auth` holds a secret reference (`env:` or `file:`), never the secret itself.
-- Protocol and preset are fixed at creation so saved resources stay valid.

CREATE TABLE connections (
    id                    text PRIMARY KEY CHECK (id ~ '^[a-z][a-z0-9-]{1,39}$'),
    display_name          text NOT NULL,
    protocol              text NOT NULL CHECK (protocol IN ('openai_compatible', 'bedrock')),
    preset                text,
    base_url              text,
    region                text,
    api_version           text,
    auth                  jsonb NOT NULL DEFAULT '{"kind": "none"}'::jsonb,
    allow_private_network boolean NOT NULL DEFAULT false,
    enabled               boolean NOT NULL DEFAULT true,
    created_by            uuid REFERENCES principals (id),
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now()
);
