-- Operator registrations of upstream MCP servers. Registrations are inert: nothing reads this
-- table to open a connection, and the check on `enabled` keeps every row disabled until a later
-- migration adds governed discovery and execution. `auth` holds a secret reference (`env:` or
-- `file:`), never the secret itself.

CREATE TABLE mcp_upstreams (
    id                    text PRIMARY KEY,
    display_name          text NOT NULL,
    endpoint_url          text NOT NULL,
    auth                  jsonb NOT NULL DEFAULT '{"kind":"none"}'::jsonb,
    allow_private_network boolean NOT NULL DEFAULT false,
    enabled               boolean NOT NULL DEFAULT false CHECK (enabled = false),
    created_by            uuid NOT NULL REFERENCES principals(id),
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now()
);
