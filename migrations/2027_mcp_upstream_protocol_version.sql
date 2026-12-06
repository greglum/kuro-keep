-- The MCP revision an upstream answered at its last successful tool sync: a hint for later calls,
-- never authority. It is NULL (unknown) until a sync saves it, and the operator patch and restore
-- clear it again. Writing it leaves `updated_at`, the operator's approval fence, alone.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

ALTER TABLE mcp_upstreams ADD COLUMN negotiated_protocol_version text;
