-- Governed execution of upstream MCP tools. An upstream may now be enabled, and its tools are
-- pinned here by an operator sync: each row keeps the definition the operator can review and a
-- SHA-256 of its canonical JSON. A tool runs only while it is approved for exactly the hash it has
-- now (`approved_sha256 = definition_sha256`), so a changed definition stops it until re-approved.
-- A call also needs an app grant and a user or group grant on that one tool.

ALTER TABLE mcp_upstreams DROP CONSTRAINT IF EXISTS mcp_upstreams_enabled_check;

CREATE TABLE mcp_upstream_tools (
    upstream_id        text NOT NULL REFERENCES mcp_upstreams (id) ON DELETE CASCADE,
    tool_name          text NOT NULL,
    title              text,
    description        text NOT NULL DEFAULT '',
    input_schema       jsonb NOT NULL,
    annotations        jsonb,
    definition_sha256  text NOT NULL,
    approved           boolean NOT NULL DEFAULT false,
    approved_sha256    text,
    approved_by        uuid REFERENCES principals (id),
    approved_at        timestamptz,
    last_discovered_at timestamptz NOT NULL DEFAULT now(),
    removed_upstream   boolean NOT NULL DEFAULT false,
    PRIMARY KEY (upstream_id, tool_name)
);
CREATE INDEX mcp_upstream_tools_approved ON mcp_upstream_tools (upstream_id, approved);

CREATE TABLE app_mcp_tool_grants (
    app_id      text NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
    upstream_id text NOT NULL,
    tool_name   text NOT NULL,
    granted_by  uuid NOT NULL REFERENCES principals (id),
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (app_id, upstream_id, tool_name),
    FOREIGN KEY (upstream_id, tool_name) REFERENCES mcp_upstream_tools (upstream_id, tool_name) ON DELETE CASCADE
);
CREATE INDEX app_mcp_tool_grants_tool ON app_mcp_tool_grants (upstream_id, tool_name);

CREATE TABLE user_mcp_tool_grants (
    principal_id uuid NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    upstream_id  text NOT NULL,
    tool_name    text NOT NULL,
    granted_by   uuid NOT NULL REFERENCES principals (id),
    created_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (principal_id, upstream_id, tool_name),
    FOREIGN KEY (upstream_id, tool_name) REFERENCES mcp_upstream_tools (upstream_id, tool_name) ON DELETE CASCADE
);
CREATE INDEX user_mcp_tool_grants_tool ON user_mcp_tool_grants (upstream_id, tool_name);

CREATE TABLE group_mcp_tool_grants (
    group_id    text NOT NULL REFERENCES groups (id) ON DELETE CASCADE,
    upstream_id text NOT NULL,
    tool_name   text NOT NULL,
    granted_by  uuid NOT NULL REFERENCES principals (id),
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (group_id, upstream_id, tool_name),
    FOREIGN KEY (upstream_id, tool_name) REFERENCES mcp_upstream_tools (upstream_id, tool_name) ON DELETE CASCADE
);
CREATE INDEX group_mcp_tool_grants_tool ON group_mcp_tool_grants (upstream_id, tool_name);
